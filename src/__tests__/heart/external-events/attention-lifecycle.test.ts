import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { afterEach, describe, expect, it, vi } from "vitest"

import {
  advanceExternalEventsFromAwait,
  advanceExternalEventFromAwait,
  bindPrivilegedFailsafeArtifact,
  buildExternalEventMessage,
  claimExternalEvent,
  commitExternalEventDisposition,
  deadLetterExternalEvent,
  failExternalEventAttempt,
  isExternalEventUndispatchedStale,
  listExternalEventStatus,
  readExternalEventRecord,
  reconcileExternalEvent,
  recordExternalEvent,
  reviveExternalEventAfterRecovery,
  renewExternalEventClaim,
  externalEventRecordPath,
  UNDISPATCHED_EXTERNAL_EVENT_MAX_AGE_MS,
} from "../../../heart/external-events/router"
import { useButlerProduct } from "../../test-helpers/butler-product"

const roots: string[] = []

function root(): string {
  const value = fs.mkdtempSync(path.join(os.tmpdir(), "external-attention-"))
  roots.push(value)
  return value
}

afterEach(() => {
  vi.restoreAllMocks()
  for (const value of roots.splice(0)) fs.rmSync(value, { recursive: true, force: true })
})

describe("external event attention lifecycle", () => {
  useButlerProduct()
  it("wakes once before classification and updates unchanged evidence without another generation", () => {
    const eventRoot = root()
    const input = {
      agent: "sanctuary",
      source: "sanctuary-health",
      eventType: "health.observed",
      eventId: "container:jellyfin",
      observationRevision: "rev-1",
      transition: "opened" as const,
      evidence: ["Jellyfin is stopped"],
    }

    const first = recordExternalEvent(input, { root: eventRoot, now: () => "2026-08-29T17:00:00.000Z" })
    const duplicate = recordExternalEvent(input, { root: eventRoot, now: () => "2026-08-29T17:01:00.000Z" })

    expect(first).toMatchObject({ schemaVersion: 2, executionState: "received", generation: 1, shouldWake: true })
    expect(duplicate).toMatchObject({ executionState: "received", generation: 1, duplicateCount: 1, shouldWake: false })
  })

  it("persists a Butler disposition and evaluates only its saved wake predicate", () => {
    const eventRoot = root()
    const first = recordExternalEvent({
      agent: "sanctuary", source: "sanctuary-health", eventType: "health.observed", eventId: "container:books",
      observationRevision: "rev-1", transition: "opened", evidence: ["Books is stopped"],
    }, { root: eventRoot, now: () => "2026-08-29T17:00:00.000Z" })
    const claimed = claimExternalEvent(first.recordPath, {
      owner: "private-runtime:1", expectedVersion: first.version, expectedGeneration: 1,
      now: () => "2026-08-29T17:00:01.000Z", leaseMs: 30_000,
    })
    const handled = commitExternalEventDisposition(first.recordPath, {
      owner: "private-runtime:1", expectedVersion: claimed.version, expectedGeneration: 1,
      now: () => "2026-08-29T17:00:02.000Z",
      disposition: {
        classifiedRevision: "rev-1", classification: "expected", stewardPolicy: { kind: "current", key: "service:books", version: 3 },
        decision: "silent", reason: "Books is intentionally available only when requested.", nextWake: { kind: "on_change" },
        careId: null, awaitId: null, actionRefs: [], verificationRefs: [],
      },
    })

    expect(handled).toMatchObject({ executionState: "handled", shouldWake: false, disposition: { reason: "Books is intentionally available only when requested." } })
    expect(listExternalEventStatus(eventRoot)).toEqual([expect.objectContaining({
      source: "sanctuary-health", eventId: "container:books", executionState: "handled", classification: "expected",
      decision: "silent", reason: "Books is intentionally available only when requested.", stewardPolicy: { kind: "current", key: "service:books", version: 3 },
    })])

    const unchanged = recordExternalEvent({
      agent: "sanctuary", source: "sanctuary-health", eventType: "health.observed", eventId: "container:books",
      observationRevision: "rev-1", transition: "unchanged", evidence: ["Books is stopped"],
    }, { root: eventRoot, now: () => "2026-08-29T17:05:00.000Z" })
    const changed = recordExternalEvent({
      agent: "sanctuary", source: "sanctuary-health", eventType: "health.observed", eventId: "container:books",
      observationRevision: "rev-2", transition: "changed", evidence: ["Books is unhealthy rather than stopped"],
    }, { root: eventRoot, now: () => "2026-08-29T17:06:00.000Z" })

    expect(unchanged).toMatchObject({ generation: 1, executionState: "handled", shouldWake: false })
    expect(changed).toMatchObject({ generation: 2, executionState: "received", shouldWake: true })
    expect(changed.disposition).toBeNull()
  })

  it("fences claims by version and generation, retries with a bound, and reclaims stale leases", () => {
    const eventRoot = root()
    const first = recordExternalEvent({
      agent: "sanctuary", source: "guard", eventType: "download.failed", eventId: "usenet-credit",
      observationRevision: "rev-1", transition: "opened",
    }, { root: eventRoot, now: () => "2026-08-29T17:00:00.000Z" })
    const claim = claimExternalEvent(first.recordPath, {
      owner: "worker-a", expectedVersion: first.version, expectedGeneration: 1,
      now: () => "2026-08-29T17:00:01.000Z", leaseMs: 1_000,
    })

    expect(() => claimExternalEvent(first.recordPath, {
      owner: "worker-b", expectedVersion: first.version, expectedGeneration: 1,
      now: () => "2026-08-29T17:00:01.500Z", leaseMs: 1_000,
    })).toThrow(/CAS|claimed/u)

    const retry = failExternalEventAttempt(first.recordPath, {
      owner: "worker-a", expectedVersion: claim.version, expectedGeneration: 1, error: "provider timeout",
      now: () => "2026-08-29T17:00:02.000Z", maxAttempts: 2, baseDelayMs: 1_000,
    })
    expect(retry).toMatchObject({ executionState: "retry_wait", attemptCount: 1, nextAttemptAt: "2026-08-29T17:00:03.000Z" })

    const secondClaim = claimExternalEvent(first.recordPath, {
      owner: "worker-b", expectedVersion: retry.version, expectedGeneration: 1,
      now: () => "2026-08-29T17:00:03.000Z", leaseMs: 1_000,
    })
    const dead = failExternalEventAttempt(first.recordPath, {
      owner: "worker-b", expectedVersion: secondClaim.version, expectedGeneration: 1, error: "provider unavailable",
      now: () => "2026-08-29T17:00:04.000Z", maxAttempts: 2, baseDelayMs: 1_000,
    })
    expect(dead).toMatchObject({ executionState: "dead_letter", attemptCount: 2, nextAttemptAt: null })

    const other = recordExternalEvent({
      agent: "sanctuary", source: "guard", eventType: "download.failed", eventId: "another",
    }, { root: eventRoot, now: () => "2026-08-29T18:00:00.000Z" })
    claimExternalEvent(other.recordPath, {
      owner: "crashed-worker", expectedVersion: other.version, expectedGeneration: 1,
      now: () => "2026-08-29T18:00:00.000Z", leaseMs: 1_000,
    })
    const reclaimed = reconcileExternalEvent(other.recordPath, {
      now: () => "2026-08-29T18:00:02.000Z", maxAttempts: 3, baseDelayMs: 1_000,
    })
    expect(reclaimed).toMatchObject({ executionState: "retry_wait", claimOwner: null, lastError: "execution lease expired" })
  })

  it("directly reclaims an expired running lease with a new attempt owner", () => {
    const eventRoot = root()
    const first = recordExternalEvent({ agent: "sanctuary", source: "guard", eventType: "health.observed", eventId: "expired-direct" }, { root: eventRoot, now: () => "2026-08-29T18:00:00.000Z" })
    const expired = claimExternalEvent(first.recordPath, { owner: "worker-a", expectedVersion: first.version, expectedGeneration: 1, leaseMs: 1, now: () => "2026-08-29T18:00:00.000Z" })
    expect(claimExternalEvent(first.recordPath, { owner: "worker-b", expectedVersion: expired.version, expectedGeneration: 1, now: () => "2026-08-29T18:00:01.000Z" })).toMatchObject({ claimOwner: "worker-b", attemptCount: 2 })
  })

  it("types an exhausted execution lease and requires inspect-before-action on its single recovery", () => {
    const eventRoot = root()
    const first = recordExternalEvent({ agent: "sanctuary", source: "guard", eventType: "health.observed", eventId: "expired-dead" }, {
      root: eventRoot,
      now: () => "2026-08-29T18:00:00.000Z",
    })
    claimExternalEvent(first.recordPath, {
      owner: "crashed-worker", expectedVersion: first.version, expectedGeneration: 1,
      now: () => "2026-08-29T18:00:00.000Z", leaseMs: 1_000,
    })
    const dead = reconcileExternalEvent(first.recordPath, {
      now: () => "2026-08-29T18:00:02.000Z", maxAttempts: 1, baseDelayMs: 1_000,
    })
    expect(dead).toMatchObject({
      executionState: "dead_letter",
      lastError: "execution lease expired",
      failureProvenance: { class: "execution_lease_expired", failedAt: "2026-08-29T18:00:02.000Z" },
    })

    const revival = reviveExternalEventAfterRecovery(dead.recordPath, {
      expectedVersion: dead.version,
      expectedGeneration: dead.generation,
      evidence: { class: "execution_lease_expired", observedAt: "2026-08-29T18:00:03.000Z" },
      now: () => "2026-08-29T18:00:03.000Z",
    })
    expect(revival.revived).toBe(true)
    expect(buildExternalEventMessage(revival.record)).toContain("Inspect the current system state before taking any action")

    const recoveredClaim = claimExternalEvent(dead.recordPath, {
      owner: "recovery-worker", expectedVersion: revival.record.version, expectedGeneration: 1,
      now: () => "2026-08-29T18:00:04.000Z",
    })
    const failedAgain = failExternalEventAttempt(dead.recordPath, {
      owner: recoveredClaim.claimOwner!, expectedVersion: recoveredClaim.version, expectedGeneration: 1,
      error: "recovery turn also expired", failureClass: "execution_lease_expired", maxAttempts: 5,
      now: () => "2026-08-29T18:00:05.000Z",
    })
    expect(failedAgain).toMatchObject({ executionState: "dead_letter", recoveryGrant: { generation: 1 } })
  })

  it("reclassifies a consumed provider recovery only when trusted lease reconciliation observes expiry", () => {
    const eventRoot = root()
    const first = recordExternalEvent({ agent: "sanctuary", source: "guard", eventType: "health.observed", eventId: "provider-then-expired" }, { root: eventRoot, now: () => "2026-08-29T18:00:00.000Z" })
    const providerClaim = claimExternalEvent(first.recordPath, { owner: "provider-worker", expectedVersion: first.version, expectedGeneration: 1, now: () => "2026-08-29T18:00:00.000Z" })
    const providerDead = failExternalEventAttempt(first.recordPath, { owner: "provider-worker", expectedVersion: providerClaim.version, expectedGeneration: 1, error: "provider unavailable", failureClass: "provider_lane_unavailable", maxAttempts: 1, now: () => "2026-08-29T18:00:01.000Z" })
    const providerRecovery = reviveExternalEventAfterRecovery(first.recordPath, { expectedVersion: providerDead.version, expectedGeneration: 1, evidence: { class: "provider_lane_unavailable", observedAt: "2026-08-29T18:00:02.000Z" }, now: () => "2026-08-29T18:00:02.000Z" })
    expect(providerRecovery.revived).toBe(true)
    const recoveryClaim = claimExternalEvent(first.recordPath, { owner: "recovery-worker", expectedVersion: providerRecovery.record.version, expectedGeneration: 1, leaseMs: 1_000, now: () => "2026-08-29T18:00:03.000Z" })

    const leaseDead = reconcileExternalEvent(first.recordPath, { now: () => "2026-08-29T18:00:05.000Z" })
    expect(leaseDead).toMatchObject({ executionState: "dead_letter", failureProvenance: { class: "execution_lease_expired", failedAt: "2026-08-29T18:00:05.000Z" } })
    expect(leaseDead.recoveryGrant).toBeUndefined()

    const leaseRecovery = reviveExternalEventAfterRecovery(first.recordPath, { expectedVersion: leaseDead.version, expectedGeneration: 1, evidence: { class: "execution_lease_expired", observedAt: "2026-08-29T18:00:06.000Z" }, now: () => "2026-08-29T18:00:06.000Z" })
    expect(leaseRecovery.revived).toBe(true)
    expect(buildExternalEventMessage(leaseRecovery.record)).toContain("Inspect the current system state before taking any action")

    const secondClaim = claimExternalEvent(first.recordPath, { owner: "second-recovery", expectedVersion: leaseRecovery.record.version, expectedGeneration: 1, leaseMs: 1_000, now: () => "2026-08-29T18:00:07.000Z" })
    const permanentlyDead = reconcileExternalEvent(first.recordPath, { now: () => "2026-08-29T18:00:09.000Z" })
    expect(permanentlyDead).toMatchObject({ executionState: "dead_letter", recoveryGrant: { generation: 1 }, failureProvenance: { class: "execution_lease_expired" } })
    expect(reviveExternalEventAfterRecovery(first.recordPath, { expectedVersion: permanentlyDead.version, expectedGeneration: 1, evidence: { class: "execution_lease_expired", observedAt: "2026-08-29T18:00:10.000Z" } })).toMatchObject({ revived: false, reason: "grant_consumed" })
    expect(recoveryClaim.executionState).toBe("running")
    expect(secondClaim.executionState).toBe("running")
  })

  describe("exhausted recovery reopening", () => {
    const input = { agent: "sanctuary", source: "guard", eventType: "health.observed", eventId: "parity", observationRevision: "rev-1" }
    const at = (iso: string) => ({ now: () => iso })
    const shift = (iso: string, ms: number) => new Date(Date.parse(iso) + ms).toISOString()
    const exhaust = (eventRoot: string, failedAt = "2026-09-02T02:39:55.000Z") => {
      const first = recordExternalEvent(input, { root: eventRoot, ...at(shift(failedAt, -3_600_000)) })
      claimExternalEvent(first.recordPath, { owner: "a", expectedVersion: first.version, expectedGeneration: 1, leaseMs: 1_000, now: () => shift(failedAt, -3_599_000) })
      const dead = reconcileExternalEvent(first.recordPath, { now: () => failedAt, maxAttempts: 1 })
      const revived = reviveExternalEventAfterRecovery(first.recordPath, { expectedVersion: dead.version, expectedGeneration: 1, evidence: { class: "execution_lease_expired", observedAt: shift(failedAt, 120_000) }, now: () => shift(failedAt, 137_000) })
      if (!revived.revived) throw new Error("expected revival")
      claimExternalEvent(first.recordPath, { owner: "b", expectedVersion: revived.record.version, expectedGeneration: 1, leaseMs: 1_000, now: () => shift(failedAt, 200_000) })
      const permanent = reconcileExternalEvent(first.recordPath, { now: () => shift(failedAt, 260_000) })
      expect(permanent).toMatchObject({ executionState: "dead_letter", recoveryGrant: { generation: 1 }, failureProvenance: { class: "execution_lease_expired", failedAt } })
      return permanent
    }
    const wakes = (eventRoot: string, iso: string) => recordExternalEvent(input, { root: eventRoot, ...at(iso) }).shouldWake === true
    // The record's slot is the UTC hour modulo 6 in which a still-observed receipt may reopen it.
    const slotHour = (): number => {
      const hours = [0, 1, 2, 3, 4, 5].filter((hour) => {
        const probeRoot = root()
        exhaust(probeRoot)
        return wakes(probeRoot, `2026-09-10T0${hour}:40:00.000Z`)
      })
      expect(hours).toHaveLength(1)
      return hours[0]!
    }

    it("keeps an exhausted record dormant inside the cooldown, then opens a new generation in exactly one hour of the following six", () => {
      const eventRoot = root()
      exhaust(eventRoot)
      const slot = slotHour()
      const reopenedAt = `2026-09-10T0${slot}:40:00.000Z`
      const reopened = recordExternalEvent(input, { root: eventRoot, ...at(reopenedAt) })
      expect(reopened).toMatchObject({ executionState: "received", generation: 2, attemptCount: 0, shouldWake: true, lastError: null, duplicateCount: 1 })
      expect(reopened.failureProvenance).toBeUndefined()
      expect(reopened.recoveryGrant).toBeUndefined()
      // A second receipt in the same slot hour does not bump the generation again.
      expect(recordExternalEvent(input, { root: eventRoot, ...at(shift(reopenedAt, 15 * 60_000)) })).toMatchObject({ executionState: "received", generation: 2, shouldWake: false })
    })

    it("honours the six-hour cooldown to the millisecond even inside the slot hour", () => {
      const slot = slotHour()
      const boundary = `2026-09-10T${12 + slot}:00:00.000Z`
      const failedAt = shift(boundary, -6 * 3_600_000)
      const before = root(); exhaust(before, failedAt)
      expect(wakes(before, shift(boundary, -1))).toBe(false)
      const exact = root(); exhaust(exact, failedAt)
      expect(wakes(exact, boundary)).toBe(true)
    })

    it("stays bounded when a reopened generation fails again", () => {
      const eventRoot = root()
      exhaust(eventRoot)
      const slot = slotHour()
      const reopenedAt = `2026-09-10T0${slot}:40:00.000Z`
      const reopened = recordExternalEvent(input, { root: eventRoot, ...at(reopenedAt) })
      const claim = claimExternalEvent(reopened.recordPath, { owner: "c", expectedVersion: reopened.version, expectedGeneration: 2, leaseMs: 1_000, now: () => shift(reopenedAt, 1_000) })
      const dead = reconcileExternalEvent(reopened.recordPath, { now: () => shift(reopenedAt, 10_000), maxAttempts: 1 })
      expect(claim.executionState).toBe("running")
      expect(dead).toMatchObject({ executionState: "dead_letter", generation: 2, failureProvenance: { failedAt: shift(reopenedAt, 10_000) } })
      for (let hour = 0; hour < 48; hour += 1) expect(wakes(eventRoot, shift(reopenedAt, 3_600_000 * (hour + 1)))).toBe(false)
    })

    it("never reopens records without provenance, without a spent grant, or with a disposition", () => {
      const noProvenance = root()
      const first = recordExternalEvent(input, { root: noProvenance, ...at("2026-09-02T02:00:00.000Z") })
      const claim = claimExternalEvent(first.recordPath, { owner: "a", expectedVersion: first.version, expectedGeneration: 1, now: () => "2026-09-02T02:00:01.000Z" })
      failExternalEventAttempt(first.recordPath, { owner: "a", expectedVersion: claim.version, expectedGeneration: 1, error: "poison", maxAttempts: 1, now: () => "2026-09-02T02:00:02.000Z" })
      const noGrant = root()
      const second = recordExternalEvent(input, { root: noGrant, ...at("2026-09-02T02:00:00.000Z") })
      claimExternalEvent(second.recordPath, { owner: "a", expectedVersion: second.version, expectedGeneration: 1, leaseMs: 1_000, now: () => "2026-09-02T02:00:01.000Z" })
      expect(reconcileExternalEvent(second.recordPath, { now: () => "2026-09-02T02:39:55.000Z", maxAttempts: 1 })).toMatchObject({ executionState: "dead_letter", failureProvenance: { class: "execution_lease_expired" } })
      const withDisposition = root()
      const third = recordExternalEvent(input, { root: withDisposition, ...at("2026-09-02T02:00:00.000Z") })
      exhaust(withDisposition)
      const patched = JSON.parse(fs.readFileSync(third.recordPath, "utf8"))
      patched.disposition = { classification: "false_alarm", decision: "none", nextWake: { kind: "none" } }
      fs.writeFileSync(third.recordPath, JSON.stringify(patched))
      for (const eventRoot of [noProvenance, noGrant, withDisposition]) {
        for (let hour = 0; hour < 6; hour += 1) expect(wakes(eventRoot, `2026-09-10T0${hour}:40:00.000Z`)).toBe(false)
      }
    })

    it("never reopens an exhausted record whose dispatch is disabled", () => {
      const eventRoot = root()
      exhaust(eventRoot)
      expect(recordExternalEvent(input, { root: eventRoot, ...at("2026-09-02T03:00:00.000Z"), dispatchEnabled: false })).toMatchObject({ dispatchEnabled: false, shouldWake: false })
      for (let hour = 0; hour < 6; hour += 1) {
        expect(recordExternalEvent(input, { root: eventRoot, ...at(`2026-09-09T0${hour}:00:00.000Z`) })).toMatchObject({ executionState: "dead_letter", generation: 1, shouldWake: false })
      }
    })

    it("does not let a receipt that disables dispatch reopen the record", () => {
      const eventRoot = root()
      exhaust(eventRoot)
      const slot = slotHour()
      expect(recordExternalEvent(input, { root: eventRoot, ...at(`2026-09-10T0${slot}:40:00.000Z`), dispatchEnabled: false })).toMatchObject({ executionState: "dead_letter", generation: 1, dispatchEnabled: false, shouldWake: false })
    })
  })

  it("does not let the general failure API clear a consumed provider recovery grant", () => {
    const eventRoot = root()
    const first = recordExternalEvent({ agent: "sanctuary", source: "guard", eventType: "health.observed", eventId: "untrusted-reclassify" }, { root: eventRoot, now: () => "2026-08-29T18:00:00.000Z" })
    const claim = claimExternalEvent(first.recordPath, { owner: "provider-worker", expectedVersion: first.version, expectedGeneration: 1 })
    const dead = failExternalEventAttempt(first.recordPath, { owner: "provider-worker", expectedVersion: claim.version, expectedGeneration: 1, error: "provider unavailable", failureClass: "provider_lane_unavailable", maxAttempts: 1, now: () => "2026-08-29T18:00:01.000Z" })
    const revived = reviveExternalEventAfterRecovery(first.recordPath, { expectedVersion: dead.version, expectedGeneration: 1, evidence: { class: "provider_lane_unavailable", observedAt: "2026-08-29T18:00:02.000Z" }, now: () => "2026-08-29T18:00:02.000Z" })
    const recoveredClaim = claimExternalEvent(first.recordPath, { owner: "recovery-worker", expectedVersion: revived.record.version, expectedGeneration: 1 })
    const failed = failExternalEventAttempt(first.recordPath, { owner: "recovery-worker", expectedVersion: recoveredClaim.version, expectedGeneration: 1, error: "claimed lease timed out", failureClass: "execution_lease_expired", now: () => "2026-08-29T18:00:03.000Z" })
    expect(failed).toMatchObject({ failureProvenance: { class: "provider_lane_unavailable" }, recoveryGrant: { generation: 1 } })
  })

  it("renews only the exact live claim so a long turn is not reclaimed", () => {
    const eventRoot = root()
    const first = recordExternalEvent({ agent: "sanctuary", source: "guard", eventType: "health.observed", eventId: "long-turn" }, { root: eventRoot, now: () => "2026-08-29T18:00:00.000Z" })
    const claimed = claimExternalEvent(first.recordPath, { owner: "worker-a", expectedVersion: first.version, expectedGeneration: 1, leaseMs: 1_000, now: () => "2026-08-29T18:00:00.000Z" })
    const renewed = renewExternalEventClaim(first.recordPath, { owner: "worker-a", expectedGeneration: 1, leaseMs: 1_000, now: () => "2026-08-29T18:00:00.900Z" })

    expect(renewed).toMatchObject({ claimOwner: "worker-a", claimExpiresAt: "2026-08-29T18:00:01.900Z" })
    expect(reconcileExternalEvent(first.recordPath, { now: () => "2026-08-29T18:00:01.100Z" })).toEqual(renewed)
    expect(() => renewExternalEventClaim(first.recordPath, { owner: "worker-b", expectedGeneration: 1 })).toThrow(/claim owner/u)
    expect(renewed.version).toBeGreaterThan(claimed.version)
  })

  describe("bounded claim callback", () => {
    function claimed() {
      const first = recordExternalEvent({
        agent: "sanctuary", source: "sanctuary-health", eventType: "health.observed",
        eventId: "container:Docker:jellyfin:availability", observationRevision: "stopped-1", transition: "opened",
      }, { root: root() })
      return claimExternalEvent(first.recordPath, { owner: "worker-a", expectedVersion: first.version, expectedGeneration: 1 })
    }

    it("holds the existing record lock across the callback and leaves disposition and reclaim busy until release", async () => {
      const first = claimed()
      const timeout = vi.spyOn(AbortSignal, "timeout")
      let release!: () => void
      const gate = new Promise<void>((resolve) => { release = resolve })
      const operation = vi.fn(async (record: ReturnType<typeof readExternalEventRecord>, signal: AbortSignal) => {
        expect(record.claimOwner).toBe("worker-a")
        expect(record.version).toBe(first.version + 1)
        expect(record.claimExpiresAt).toBe(readExternalEventRecord(first.recordPath).claimExpiresAt)
        expect(signal.aborted).toBe(false)
        await gate
        return "effect settled"
      })
      const pending = renewExternalEventClaim(first.recordPath, { owner: "worker-a", expectedGeneration: 1 }, operation)
      try {
        expect(operation).toHaveBeenCalledOnce()
        expect(timeout).toHaveBeenCalledExactlyOnceWith(25_000)
        expect(operation.mock.calls[0]![1]).toBe(timeout.mock.results[0]!.value)
        const current = readExternalEventRecord(first.recordPath)
        expect(() => commitExternalEventDisposition(first.recordPath, {
          owner: "worker-a", expectedVersion: current.version, expectedGeneration: 1,
          disposition: {
            classifiedRevision: "stopped-1", classification: "actionable", stewardPolicy: { kind: "none" },
            decision: "silent", reason: "Handled by the current turn.", nextWake: { kind: "on_change" },
            careId: null, awaitId: null, actionRefs: [], verificationRefs: [],
          },
        })).toThrow("busy")
        expect(() => claimExternalEvent(first.recordPath, {
          owner: "worker-b", expectedVersion: current.version, expectedGeneration: 1,
          now: () => new Date(Date.parse(current.claimExpiresAt!) + 1).toISOString(),
        })).toThrow("busy")
      } finally {
        release()
        await pending
      }
      await expect(pending).resolves.toBe("effect settled")
      expect(fs.existsSync(`${first.recordPath}.lock`)).toBe(false)
      const current = readExternalEventRecord(first.recordPath)
      const successor = claimExternalEvent(first.recordPath, {
        owner: "worker-b", expectedVersion: current.version, expectedGeneration: 1,
        now: () => new Date(Date.parse(current.claimExpiresAt!) + 1).toISOString(),
      })
      expect(successor.claimOwner).toBe("worker-b")
      expect(commitExternalEventDisposition(first.recordPath, {
        owner: "worker-b", expectedVersion: successor.version, expectedGeneration: 1,
        disposition: {
          classifiedRevision: "stopped-1", classification: "actionable", stewardPolicy: { kind: "none" },
          decision: "silent", reason: "Handled by the successor.", nextWake: { kind: "on_change" },
          careId: null, awaitId: null, actionRefs: [], verificationRefs: [],
        },
      }).executionState).toBe("handled")
    })

    it("releases the same lock after an asynchronous callback rejects", async () => {
      const first = claimed()
      const operation = vi.fn(async () => { throw new Error("effect receipt failed") })
      const pending = renewExternalEventClaim(first.recordPath, { owner: "worker-a", expectedGeneration: 1 }, operation)
      expect(operation).toHaveBeenCalledOnce()
      await expect(pending).rejects.toThrow("effect receipt failed")
      expect(fs.existsSync(`${first.recordPath}.lock`)).toBe(false)
      expect(renewExternalEventClaim(first.recordPath, { owner: "worker-a", expectedGeneration: 1 }).claimOwner).toBe("worker-a")
    })

    it("releases the same lock after a synchronous callback throws", () => {
      const first = claimed()
      expect(() => renewExternalEventClaim(first.recordPath, { owner: "worker-a", expectedGeneration: 1 }, () => {
        throw new Error("final validation failed")
      })).toThrow("final validation failed")
      expect(fs.existsSync(`${first.recordPath}.lock`)).toBe(false)
    })

    it("never removes a successor lock after the asynchronous owner loses its fence", async () => {
      const first = claimed()
      const ownerPath = path.join(`${first.recordPath}.lock`, "owner")
      const operation = vi.fn(async () => {
        fs.writeFileSync(ownerPath, "successor-owner")
        await Promise.resolve()
        return "settled"
      })
      const pending = renewExternalEventClaim(first.recordPath, { owner: "worker-a", expectedGeneration: 1 }, operation)
      expect(operation).toHaveBeenCalledOnce()
      await expect(pending).resolves.toBe("settled")
      expect(fs.readFileSync(ownerPath, "utf8")).toBe("successor-owner")
    })

    it("rejects an expired claim before callback renewal without changing its bytes", () => {
      const first = claimed()
      const before = fs.readFileSync(first.recordPath, "utf8")
      const operation = vi.fn(async () => undefined)
      expect(() => renewExternalEventClaim(first.recordPath, {
        owner: "worker-a", expectedGeneration: 1, now: () => first.claimExpiresAt!,
      }, operation)).toThrow("expired")
      expect(operation).not.toHaveBeenCalled()
      expect(fs.readFileSync(first.recordPath, "utf8")).toBe(before)
      expect(fs.existsSync(`${first.recordPath}.lock`)).toBe(false)
    })

    it("does not renew a callback claim whose expiry is absent", () => {
      const first = claimed()
      fs.writeFileSync(first.recordPath, JSON.stringify({ ...first, claimExpiresAt: null }))
      const before = fs.readFileSync(first.recordPath, "utf8")
      const operation = vi.fn(async () => undefined)
      expect(() => renewExternalEventClaim(first.recordPath, { owner: "worker-a", expectedGeneration: 1 }, operation)).toThrow("expired")
      expect(operation).not.toHaveBeenCalled()
      expect(fs.readFileSync(first.recordPath, "utf8")).toBe(before)
      expect(fs.existsSync(`${first.recordPath}.lock`)).toBe(false)
    })

    it.each([
      [{ owner: "worker-b", expectedGeneration: 1 }, "owner mismatch"],
      [{ owner: "worker-a", expectedGeneration: 2 }, "generation mismatch"],
      [{ owner: "worker-a", expectedGeneration: 1, leaseMs: 0 }, "renewal is invalid"],
    ])("keeps callback admission fail-closed for %j", (input, reason) => {
      const first = claimed()
      const before = fs.readFileSync(first.recordPath, "utf8")
      const operation = vi.fn(async () => undefined)
      expect(() => renewExternalEventClaim(first.recordPath, input, operation)).toThrow(reason)
      expect(operation).not.toHaveBeenCalled()
      expect(fs.readFileSync(first.recordPath, "utf8")).toBe(before)
      expect(fs.existsSync(`${first.recordPath}.lock`)).toBe(false)
    })

    it("preserves synchronous renewal without creating a callback deadline", () => {
      const first = claimed()
      const timeout = vi.spyOn(AbortSignal, "timeout")
      const renewed = renewExternalEventClaim(first.recordPath, { owner: "worker-a", expectedGeneration: 1 })
      expect(renewed).toMatchObject({ claimOwner: "worker-a", version: first.version + 1 })
      expect(renewed).not.toBeInstanceOf(Promise)
      expect(timeout).not.toHaveBeenCalled()
      expect(fs.existsSync(`${first.recordPath}.lock`)).toBe(false)
    })
  })

  it("rejects unbounded event input before writing a receipt", () => {
    const eventRoot = root()
    expect(() => recordExternalEvent({
      agent: "sanctuary",
      source: "guard",
      eventType: "health.observed",
      eventId: "oversized",
      evidence: Array.from({ length: 33 }, () => "evidence"),
    }, { root: eventRoot })).toThrow(/bounded/u)
    expect(fs.readdirSync(eventRoot, { recursive: true })).toEqual([])
  })

  it("rejects an unbounded disposition without changing the live claim", () => {
    const eventRoot = root()
    const first = recordExternalEvent({ agent: "sanctuary", source: "guard", eventType: "health.observed", eventId: "bounded-disposition" }, { root: eventRoot })
    const claimed = claimExternalEvent(first.recordPath, { owner: "lease-1", expectedVersion: first.version, expectedGeneration: 1 })
    expect(() => commitExternalEventDisposition(first.recordPath, {
      owner: "lease-1", expectedVersion: claimed.version, expectedGeneration: 1,
      disposition: {
        classifiedRevision: claimed.observationRevision, classification: "resolved", stewardPolicy: { kind: "current", key: "service:test", version: 1 }, decision: "silent",
        reason: "r".repeat(4_097), nextWake: { kind: "on_change" }, careId: null, awaitId: null, actionRefs: [], verificationRefs: [],
      },
    })).toThrow(/bounded/u)
    expect(readExternalEventRecord(first.recordPath)).toEqual(claimed)
  })

  it("compacts oldest handled receipts but preserves active and dead-letter truth", () => {
    const eventRoot = root()
    const sourceDir = path.join(eventRoot, "sanctuary", "guard")
    fs.mkdirSync(sourceDir, { recursive: true })
    const template = recordExternalEvent({ agent: "sanctuary", source: "guard", eventType: "health.observed", eventId: "template" }, { root: eventRoot })
    fs.unlinkSync(template.recordPath)
    for (let index = 0; index < 512; index += 1) {
      const state = index === 510 ? "received" : index === 511 ? "dead_letter" : "handled"
      const recordPath = path.join(sourceDir, `old-${String(index).padStart(3, "0")}.json`)
      fs.writeFileSync(recordPath, JSON.stringify({ ...template, eventId: `old-${index}`, recordPath, executionState: state, updatedAt: new Date(index).toISOString() }))
    }

    const newest = recordExternalEvent({ agent: "sanctuary", source: "guard", eventType: "health.observed", eventId: "new" }, { root: eventRoot })
    const statuses = listExternalEventStatus(eventRoot)
    expect(statuses).toHaveLength(512)
    expect(statuses.some((row) => row.eventId === "old-510" && row.executionState === "received")).toBe(true)
    expect(statuses.some((row) => row.eventId === "old-511" && row.executionState === "dead_letter")).toBe(true)
    expect(statuses.some((row) => row.recordPath === newest.recordPath)).toBe(true)
    expect(statuses.find((row) => row.recordPath === newest.recordPath)?.retentionSummary).toMatchObject({ compactedHandledCount: 1 })
  })

  it("merges prior retention bounds and fails closed when capacity contains no handled receipt", () => {
    const eventRoot = root()
    const sourceDir = path.join(eventRoot, "sanctuary", "guard")
    fs.mkdirSync(sourceDir, { recursive: true })
    const template = recordExternalEvent({ agent: "sanctuary", source: "guard", eventType: "health.observed", eventId: "template" }, { root: eventRoot })
    fs.unlinkSync(template.recordPath)
    for (let index = 0; index < 513; index += 1) {
      const recordPath = path.join(sourceDir, `handled-${index}.json`)
      fs.writeFileSync(recordPath, JSON.stringify({
        ...template,
        eventId: `handled-${index}`,
        recordPath,
        executionState: "handled",
        updatedAt: new Date(index * 1_000).toISOString(),
        ...(index === 0 ? { retentionSummary: { compactedHandledCount: 2, oldestCompactedAt: new Date(-1_000).toISOString(), newestCompactedAt: new Date(99_999).toISOString(), digest: "a".repeat(64) } } : {}),
      }))
    }
    const newest = recordExternalEvent({ agent: "sanctuary", source: "guard", eventType: "health.observed", eventId: "new" }, { root: eventRoot })
    expect(newest.retentionSummary).toMatchObject({ compactedHandledCount: 4, oldestCompactedAt: new Date(-1_000).toISOString(), newestCompactedAt: new Date(99_999).toISOString() })

    const blockedRoot = root()
    const blockedDir = path.join(blockedRoot, "sanctuary", "guard")
    fs.mkdirSync(blockedDir, { recursive: true })
    for (let index = 0; index < 512; index += 1) {
      const recordPath = path.join(blockedDir, `active-${index}.json`)
      fs.writeFileSync(recordPath, JSON.stringify({ ...template, eventId: `active-${index}`, recordPath, executionState: "received" }))
    }
    expect(() => recordExternalEvent({ agent: "sanctuary", source: "guard", eventType: "health.observed", eventId: "blocked" }, { root: blockedRoot })).toThrow("capacity is exhausted")
  })

  it("bounds distinct sources per agent before creating another source directory", () => {
    const eventRoot = root()
    const agentDir = path.join(eventRoot, "sanctuary")
    for (let index = 0; index < 64; index += 1) fs.mkdirSync(path.join(agentDir, `source-${index}`), { recursive: true })
    expect(() => recordExternalEvent({ agent: "sanctuary", source: "source-overflow", eventType: "health.observed", eventId: "event" }, { root: eventRoot })).toThrow(/source capacity/u)
    expect(fs.existsSync(path.join(agentDir, "source-overflow"))).toBe(false)
  })

  it("uses a cross-process record lock and reclaims only stale lock directories", () => {
    const eventRoot = root()
    const first = recordExternalEvent({ agent: "sanctuary", source: "guard", eventType: "download.failed", eventId: "locked" }, { root: eventRoot })
    const lockPath = `${first.recordPath}.lock`
    fs.mkdirSync(lockPath)
    expect(() => claimExternalEvent(first.recordPath, { owner: "worker", expectedVersion: first.version, expectedGeneration: 1 })).toThrow(/busy/u)
    const stale = new Date(Date.now() - 31_000)
    fs.utimesSync(lockPath, stale, stale)
    expect(claimExternalEvent(first.recordPath, { owner: "worker", expectedVersion: first.version, expectedGeneration: 1 })).toMatchObject({ executionState: "running" })
    expect(fs.existsSync(lockPath)).toBe(false)
  })

  it("fails closed when stale-lock cleanup cannot establish a successor lock", () => {
    const eventRoot = root()
    const first = recordExternalEvent({ agent: "sanctuary", source: "guard", eventType: "download.failed", eventId: "broken-lock" }, { root: eventRoot })
    const lockPath = `${first.recordPath}.lock`
    fs.mkdirSync(path.join(lockPath, "owner"), { recursive: true })
    const stale = new Date(Date.now() - 31_000)
    fs.utimesSync(lockPath, stale, stale)
    expect(() => claimExternalEvent(first.recordPath, { owner: "worker", expectedVersion: first.version, expectedGeneration: 1 })).toThrow(/busy/u)
  })

  it("uses collision-safe canonical paths and reports corrupt receipts truthfully", () => {
    const eventRoot = root()
    const slash = recordExternalEvent({ agent: "sanctuary", source: "guard", eventType: "download.failed", eventId: "a/b" }, { root: eventRoot })
    const underscore = recordExternalEvent({ agent: "sanctuary", source: "guard", eventType: "download.failed", eventId: "a_b" }, { root: eventRoot })
    expect(slash.recordPath).not.toBe(underscore.recordPath)

    const corruptPath = path.join(eventRoot, "sanctuary", "guard", "corrupt.json")
    fs.writeFileSync(corruptPath, "{bad")
    expect(listExternalEventStatus(eventRoot)).toContainEqual(expect.objectContaining({
      recordPath: corruptPath,
      corrupt: true,
      executionState: "corrupt",
      lastError: expect.stringContaining("invalid"),
    }))
  })

  it("ignores non-receipt filesystem entries while retaining invalid structured duplicate counts", () => {
    const eventRoot = root()
    fs.writeFileSync(path.join(eventRoot, "not-an-agent"), "ignored")
    fs.mkdirSync(path.join(eventRoot, "sanctuary"), { recursive: true })
    fs.writeFileSync(path.join(eventRoot, "sanctuary", "not-a-source"), "ignored")
    fs.mkdirSync(path.join(eventRoot, "sanctuary", "guard"), { recursive: true })
    fs.mkdirSync(path.join(eventRoot, "sanctuary", "guard", "directory.json"))
    fs.writeFileSync(path.join(eventRoot, "sanctuary", "guard", "notes.txt"), "ignored")
    const invalidPath = path.join(eventRoot, "sanctuary", "guard", "invalid.json")
    fs.writeFileSync(invalidPath, JSON.stringify({ duplicateCount: 4 }))

    const recorded = recordExternalEvent({ agent: "sanctuary", source: "guard", eventType: "health.observed", eventId: "invalid" }, { root: eventRoot })
    expect(recorded.duplicateCount).toBe(5)
    expect(listExternalEventStatus(eventRoot)).toHaveLength(1)
  })

  it.each([null, "invalid", []])("replaces invalid receipt shape %j safely", (invalid) => {
    const eventRoot = root()
    const receiptDir = path.join(eventRoot, "sanctuary", "guard")
    fs.mkdirSync(receiptDir, { recursive: true })
    fs.writeFileSync(path.join(receiptDir, "shape.json"), JSON.stringify(invalid))
    expect(recordExternalEvent({ agent: "sanctuary", source: "guard", eventType: "health.observed", eventId: "shape" }, { root: eventRoot })).toMatchObject({ generation: 1, duplicateCount: 1 })
  })

  it("preserves a generation claim while unchanged telemetry advances the receipt version", () => {
    const eventRoot = root()
    const first = recordExternalEvent({
      agent: "sanctuary", source: "sanctuary-health", eventType: "health.observed", eventId: "container:books",
      observationRevision: "rev-1", transition: "opened", evidence: ["Books is stopped"],
    }, { root: eventRoot, now: () => "2026-08-29T17:00:00.000Z" })
    const claimed = claimExternalEvent(first.recordPath, {
      owner: "agent-disposition:sanctuary:1", expectedVersion: first.version, expectedGeneration: first.generation,
      now: () => "2026-08-29T17:00:01.000Z",
    })
    const duplicate = recordExternalEvent({
      agent: "sanctuary", source: "sanctuary-health", eventType: "health.observed", eventId: "container:books",
      observationRevision: "rev-1", transition: "unchanged", evidence: ["Books is stopped"],
    }, { root: eventRoot, now: () => "2026-08-29T17:00:02.000Z" })

    expect(duplicate).toMatchObject({
      version: claimed.version,
      generation: claimed.generation,
      executionState: "running",
      claimOwner: "agent-disposition:sanctuary:1",
      shouldWake: false,
    })
    expect(commitExternalEventDisposition(first.recordPath, {
      owner: "agent-disposition:sanctuary:1",
      expectedVersion: duplicate.version,
      expectedGeneration: duplicate.generation,
      disposition: {
        classifiedRevision: duplicate.observationRevision,
        classification: "expected",
        stewardPolicy: { kind: "current", key: "service:books", version: 1 },
        decision: "silent",
        reason: "Expected while unused.",
        nextWake: { kind: "on_change" },
        careId: null,
        awaitId: null,
        actionRefs: [],
        verificationRefs: [],
      },
    })).toMatchObject({ executionState: "handled" })
  })

  it("fences changed evidence behind the running generation and promotes it after disposition", () => {
    const eventRoot = root()
    const first = recordExternalEvent({ agent: "sanctuary", source: "guard", eventType: "health.observed", eventId: "array", observationRevision: "rev-1", evidence: ["array degraded"] }, { root: eventRoot })
    const claimed = claimExternalEvent(first.recordPath, { owner: "lease-1", expectedVersion: first.version, expectedGeneration: first.generation })
    const pending = recordExternalEvent({ agent: "sanctuary", source: "guard", eventType: "health.observed", eventId: "array", observationRevision: "rev-2", transition: "changed", evidence: ["array degraded and disk hot"] }, { root: eventRoot })

    expect(pending).toMatchObject({ generation: 1, observationRevision: "rev-1", executionState: "running", pendingObservation: { observationRevision: "rev-2" } })
    const promoted = commitExternalEventDisposition(first.recordPath, {
      owner: "lease-1",
      expectedVersion: pending.version,
      expectedGeneration: 1,
      disposition: {
        classifiedRevision: "rev-1",
        classification: "needs_attention",
        stewardPolicy: { kind: "current", key: "storage:health", version: 1 },
        decision: "act",
        reason: "Investigating the original degradation.",
        nextWake: { kind: "on_change" },
        careId: null,
        awaitId: null,
        actionRefs: [],
        verificationRefs: [],
      },
    })
    expect(promoted).toMatchObject({ generation: 2, observationRevision: "rev-2", executionState: "received", pendingObservation: null, disposition: null, shouldWake: true })
    expect(claimed.observationRevision).toBe("rev-1")
  })

  it("defaults optional changed-observation fields without overwriting the active generation", () => {
    const eventRoot = root()
    const first = recordExternalEvent({ agent: "sanctuary", source: "guard", eventType: "health.observed", eventId: "defaults", observationRevision: "rev-1" }, { root: eventRoot })
    claimExternalEvent(first.recordPath, { owner: "lease", expectedVersion: first.version, expectedGeneration: 1 })
    expect(recordExternalEvent({ agent: "sanctuary", source: "guard", eventType: "health.observed", eventId: "defaults", observationRevision: "rev-1" }, { root: eventRoot })).toMatchObject({ executionState: "running", shouldWake: false })
    const pending = recordExternalEvent({ agent: "sanctuary", source: "guard", eventType: "health.observed", eventId: "defaults", observationRevision: "rev-2" }, { root: eventRoot })
    expect(pending.pendingObservation).toMatchObject({ summary: null, evidence: [], payloadPath: null, priority: "high", transition: "changed" })
  })

  it("keeps a dead-lettered unchanged revision dormant", () => {
    const eventRoot = root()
    const first = recordExternalEvent({ agent: "sanctuary", source: "guard", eventType: "health.observed", eventId: "poison", observationRevision: "rev-1" }, { root: eventRoot })
    const claim = claimExternalEvent(first.recordPath, { owner: "worker", expectedVersion: first.version, expectedGeneration: 1 })
    const dead = failExternalEventAttempt(first.recordPath, { owner: "worker", expectedVersion: claim.version, expectedGeneration: 1, error: "poison", maxAttempts: 1 })
    const unchanged = recordExternalEvent({ agent: "sanctuary", source: "guard", eventType: "health.observed", eventId: "poison", observationRevision: "rev-1" }, { root: eventRoot })
    expect(dead.executionState).toBe("dead_letter")
    expect(unchanged).toMatchObject({ executionState: "dead_letter", generation: 1, shouldWake: false })
  })

  it("consumes one typed recovery grant without changing observation or attempt identity", () => {
    const eventRoot = root()
    const first = recordExternalEvent({
      agent: "sanctuary", source: "guard", eventType: "health.observed", eventId: "provider-lane", observationRevision: "rev-1",
    }, { root: eventRoot, now: () => "2026-08-29T17:00:00.000Z" })
    const claimed = claimExternalEvent(first.recordPath, {
      owner: "worker-1", expectedVersion: first.version, expectedGeneration: 1,
      now: () => "2026-08-29T17:00:01.000Z",
    })
    const dead = failExternalEventAttempt(first.recordPath, {
      owner: "worker-1", expectedVersion: claimed.version, expectedGeneration: 1,
      error: "private-runtime wake denied for sanctuary: provider lane resolution failed",
      failureClass: "provider_lane_unavailable", maxAttempts: 1,
      now: () => "2026-08-29T17:00:02.000Z",
    })

    expect(dead.failureProvenance).toEqual({ class: "provider_lane_unavailable", failedAt: "2026-08-29T17:00:02.000Z" })
    expect(reviveExternalEventAfterRecovery(dead.recordPath, {
      expectedVersion: dead.version, expectedGeneration: 1,
      evidence: { class: "provider_lane_unavailable", observedAt: "2026-08-29T17:00:02.000Z" },
    })).toMatchObject({ revived: false, reason: "stale_evidence" })

    const revived = reviveExternalEventAfterRecovery(dead.recordPath, {
      expectedVersion: dead.version, expectedGeneration: 1,
      evidence: { class: "provider_lane_unavailable", observedAt: "2026-08-29T17:00:03.000Z" },
      now: () => "2026-08-29T17:00:04.000Z",
    })
    expect(revived).toMatchObject({
      revived: true,
      record: {
        executionState: "queued", generation: 1, observationRevision: "rev-1", attemptCount: 1,
        recoveryGrant: { generation: 1, consumedAt: "2026-08-29T17:00:04.000Z" },
      },
    })

    const duplicate = recordExternalEvent({
      agent: "sanctuary", source: "guard", eventType: "health.observed", eventId: "provider-lane", observationRevision: "rev-1",
    }, { root: eventRoot, now: () => "2026-08-29T17:00:05.000Z" })
    expect(duplicate).toMatchObject({ generation: 1, recoveryGrant: { generation: 1 }, failureProvenance: dead.failureProvenance })
    const recoveryClaim = claimExternalEvent(duplicate.recordPath, {
      owner: "worker-2", expectedVersion: duplicate.version, expectedGeneration: 1,
      now: () => "2026-08-29T17:00:06.000Z",
    })
    expect(recoveryClaim.attemptCount).toBe(2)
    const deadAgain = failExternalEventAttempt(duplicate.recordPath, {
      owner: "worker-2", expectedVersion: recoveryClaim.version, expectedGeneration: 1,
      error: "still unavailable", failureClass: "managed_runtime_unavailable", maxAttempts: 5,
      now: () => "2026-08-29T17:00:07.000Z",
    })
    expect(deadAgain).toMatchObject({
      executionState: "dead_letter",
      failureProvenance: dead.failureProvenance,
      recoveryGrant: { generation: 1, consumedAt: "2026-08-29T17:00:04.000Z" },
    })
    expect(reviveExternalEventAfterRecovery(deadAgain.recordPath, {
      expectedVersion: deadAgain.version, expectedGeneration: 1,
      evidence: { class: "provider_lane_unavailable", observedAt: "2026-08-29T17:00:08.000Z" },
    })).toMatchObject({ revived: false, reason: "grant_consumed" })
    const changed = recordExternalEvent({
      agent: "sanctuary", source: "guard", eventType: "health.observed", eventId: "provider-lane", observationRevision: "rev-2",
    }, { root: eventRoot, now: () => "2026-08-29T17:00:09.000Z" })
    expect(changed).toMatchObject({ generation: 2, observationRevision: "rev-2", attemptCount: 0 })
    expect(changed.failureProvenance).toBeUndefined()
    expect(changed.recoveryGrant).toBeUndefined()
  })

  it("migrates only the anchored same-agent legacy provider denial", () => {
    const eventRoot = root()
    const makeDead = (eventId: string, error: string) => {
      const first = recordExternalEvent({ agent: "sanctuary", source: "guard", eventType: "health.observed", eventId }, {
        root: eventRoot, now: () => "2026-08-29T17:00:00.000Z",
      })
      const claim = claimExternalEvent(first.recordPath, { owner: eventId, expectedVersion: first.version, expectedGeneration: 1 })
      return failExternalEventAttempt(first.recordPath, {
        owner: eventId, expectedVersion: claim.version, expectedGeneration: 1, error, maxAttempts: 1,
        now: () => "2026-08-29T17:00:02.000Z",
      })
    }
    const exact = makeDead("exact", "private-runtime wake denied for sanctuary: provider lane resolution failed")
    const otherAgent = makeDead("other-agent", "private-runtime wake denied for slugger: provider lane resolution failed")
    const substring = makeDead("substring", "prefix private-runtime wake denied for sanctuary: provider lane resolution failed")

    expect(reviveExternalEventAfterRecovery(exact.recordPath, {
      expectedVersion: exact.version, expectedGeneration: 1,
      evidence: { class: "provider_lane_unavailable", observedAt: "2026-08-29T17:00:03.000Z" },
    })).toMatchObject({ revived: true, record: { failureProvenance: { class: "provider_lane_unavailable", failedAt: exact.updatedAt } } })
    for (const record of [otherAgent, substring]) {
      expect(reviveExternalEventAfterRecovery(record.recordPath, {
        expectedVersion: record.version, expectedGeneration: 1,
        evidence: { class: "provider_lane_unavailable", observedAt: "2026-08-29T17:00:03.000Z" },
      })).toMatchObject({ revived: false, reason: "ineligible_failure" })
    }
  })

  it("fails closed at every dead-letter revival boundary", () => {
    const eventRoot = root()
    const received = recordExternalEvent({ agent: "sanctuary", source: "guard", eventType: "health.observed", eventId: "boundaries" }, { root: eventRoot })
    expect(reviveExternalEventAfterRecovery(received.recordPath, {
      expectedVersion: received.version, expectedGeneration: 1,
      evidence: { class: "provider_lane_unavailable", observedAt: "2026-08-29T17:00:03.000Z" },
    })).toMatchObject({ revived: false, reason: "not_dead_letter" })

    const claim = claimExternalEvent(received.recordPath, { owner: "worker", expectedVersion: received.version, expectedGeneration: 1 })
    expect(() => failExternalEventAttempt(received.recordPath, {
      owner: "worker", expectedVersion: claim.version, expectedGeneration: 1, error: "bad class",
      failureClass: "other" as never, maxAttempts: 1,
    })).toThrow(/failure class/u)
    const dead = failExternalEventAttempt(received.recordPath, {
      owner: "worker", expectedVersion: claim.version, expectedGeneration: 1, error: "managed runtime missing",
      failureClass: "managed_runtime_unavailable", maxAttempts: 1,
      now: () => "2026-08-29T17:00:02.000Z",
    })
    expect(() => reviveExternalEventAfterRecovery(dead.recordPath, {
      expectedVersion: dead.version + 1, expectedGeneration: 1,
      evidence: { class: "managed_runtime_unavailable", observedAt: "2026-08-29T17:00:03.000Z" },
    })).toThrow(/CAS/u)
    expect(() => reviveExternalEventAfterRecovery(dead.recordPath, {
      expectedVersion: dead.version, expectedGeneration: 1,
      evidence: { class: "managed_runtime_unavailable", observedAt: "not-a-time" },
    })).toThrow(/evidence time/u)
    expect(() => reviveExternalEventAfterRecovery(dead.recordPath, {
      expectedVersion: dead.version, expectedGeneration: 1,
      evidence: { class: "other" as never, observedAt: "2026-08-29T17:00:03.000Z" },
    })).toThrow(/evidence class/u)
    expect(reviveExternalEventAfterRecovery(dead.recordPath, {
      expectedVersion: dead.version, expectedGeneration: 1,
      evidence: { class: "provider_lane_unavailable", observedAt: "2026-08-29T17:00:03.000Z" },
    })).toMatchObject({ revived: false, reason: "evidence_mismatch" })
    expect(() => reviveExternalEventAfterRecovery(dead.recordPath, {
      expectedVersion: dead.version, expectedGeneration: 1,
      evidence: { class: "managed_runtime_unavailable", observedAt: "2026-08-29T17:00:03.000Z" },
      now: () => "not-a-time",
    })).toThrow(/consumed time/u)

    const disabled = recordExternalEvent({ agent: "sanctuary", source: "guard", eventType: "health.observed", eventId: "boundaries" }, {
      root: eventRoot, dispatchEnabled: false,
    })
    expect(reviveExternalEventAfterRecovery(disabled.recordPath, {
      expectedVersion: disabled.version, expectedGeneration: 1,
      evidence: { class: "managed_runtime_unavailable", observedAt: "2026-08-29T17:00:03.000Z" },
    })).toMatchObject({ revived: false, reason: "dispatch_disabled" })

    const raw = JSON.parse(fs.readFileSync(disabled.recordPath, "utf8"))
    fs.writeFileSync(disabled.recordPath, JSON.stringify({ ...raw, failureProvenance: null }))
    expect(listExternalEventStatus(eventRoot)).toEqual([expect.objectContaining({ corrupt: true, failureProvenance: null, recoveryGrant: null })])
  })

  it("advances an exact await-backed disposition once and exposes persisted silence status", () => {
    const eventRoot = root()
    const first = recordExternalEvent({ agent: "sanctuary", source: "guard", eventType: "credit.low", eventId: "usenet" }, { root: eventRoot })
    const claim = claimExternalEvent(first.recordPath, { owner: "worker", expectedVersion: first.version, expectedGeneration: 1 })
    const handled = commitExternalEventDisposition(first.recordPath, {
      owner: "worker", expectedVersion: claim.version, expectedGeneration: 1,
      disposition: {
        classifiedRevision: first.observationRevision, classification: "snoozed", stewardPolicy: { kind: "current", key: "downloads:credit", version: 2 },
        decision: "silent", reason: "Ari asked for a reminder tomorrow.", nextWake: { kind: "at", at: "2026-08-30T17:00:00.000Z" },
        careId: null, awaitId: "await-top-up", actionRefs: [], verificationRefs: [],
      },
    })

    const advanced = advanceExternalEventFromAwait(first.recordPath, {
      awaitId: "await-top-up", expectedVersion: handled.version, expectedGeneration: 1,
      now: () => "2026-08-30T17:00:00.000Z",
    })
    expect(advanced).toMatchObject({ generation: 2, executionState: "queued", shouldWake: true, disposition: null })
    expect(() => advanceExternalEventFromAwait(first.recordPath, {
      awaitId: "await-top-up", expectedVersion: advanced.version, expectedGeneration: 2,
    })).toThrow(/await/u)
    expect(readExternalEventRecord(first.recordPath)).toEqual(advanced)
  })

  it("uses the current time when an await-backed advance has no injected clock", () => {
    const eventRoot = root()
    const first = recordExternalEvent({ agent: "sanctuary", source: "guard", eventType: "credit.low", eventId: "default-time" }, { root: eventRoot })
    const claim = claimExternalEvent(first.recordPath, { owner: "worker", expectedVersion: first.version, expectedGeneration: 1 })
    const handled = commitExternalEventDisposition(first.recordPath, {
      owner: "worker",
      expectedVersion: claim.version,
      expectedGeneration: 1,
      disposition: { classifiedRevision: first.observationRevision, classification: "snoozed", stewardPolicy: { kind: "current", key: "downloads:credit", version: 1 }, decision: "silent", reason: "Wait.", nextWake: { kind: "at", at: "2026-08-30T17:00:00.000Z" }, careId: null, awaitId: "await-default", actionRefs: [], verificationRefs: [] },
    })
    expect(advanceExternalEventFromAwait(first.recordPath, { awaitId: "await-default", expectedVersion: handled.version, expectedGeneration: 1 }).updatedAt).toMatch(/^\d{4}-/u)
  })

  it("rejects a time disposition without a valid await-backed return", () => {
    const eventRoot = root()
    const first = recordExternalEvent({ agent: "sanctuary", source: "guard", eventType: "credit.low", eventId: "invalid-await" }, { root: eventRoot })
    const claim = claimExternalEvent(first.recordPath, { owner: "worker", expectedVersion: first.version, expectedGeneration: 1 })
    expect(() => commitExternalEventDisposition(first.recordPath, {
      owner: "worker",
      expectedVersion: claim.version,
      expectedGeneration: 1,
      disposition: {
        classifiedRevision: first.observationRevision,
        classification: "snoozed",
        stewardPolicy: { kind: "current", key: "downloads:credit", version: 2 },
        decision: "silent",
        reason: "Wait for top-up.",
        nextWake: { kind: "at", at: "not-a-time" },
        careId: null,
        awaitId: null,
        actionRefs: [],
        verificationRefs: [],
      },
    })).toThrow(/await receipt/u)
  })

  it("rejects an unknown steward-policy shape", () => {
    const eventRoot = root()
    const first = recordExternalEvent({ agent: "sanctuary", source: "guard", eventType: "health.observed", eventId: "invalid-policy" }, { root: eventRoot })
    const claim = claimExternalEvent(first.recordPath, { owner: "worker", expectedVersion: first.version, expectedGeneration: 1 })
    expect(() => commitExternalEventDisposition(first.recordPath, {
      owner: "worker", expectedVersion: claim.version, expectedGeneration: 1,
      disposition: { classifiedRevision: first.observationRevision, classification: "resolved", stewardPolicy: { kind: "future" } as never, decision: "silent", reason: "invalid", nextWake: { kind: "on_change" }, careId: null, awaitId: null, actionRefs: [], verificationRefs: [] },
    })).toThrow("steward policy is invalid")
  })

  it("keeps a valid owner-message record on the disposition and rejects a malformed one", () => {
    const eventRoot = root()
    const first = recordExternalEvent({ agent: "sanctuary", source: "guard", eventType: "health.observed", eventId: "owner-message" }, { root: eventRoot })
    const claim = claimExternalEvent(first.recordPath, { owner: "worker", expectedVersion: first.version, expectedGeneration: 1 })
    const disposition = { classifiedRevision: first.observationRevision, classification: "needs_attention" as const, stewardPolicy: { kind: "none" as const }, decision: "report" as const, reason: "Covered by the batch warning.", nextWake: { kind: "on_change" as const }, careId: null, awaitId: null, actionRefs: [], verificationRefs: [] }
    const commit = (ownerMessage: unknown) => commitExternalEventDisposition(first.recordPath, { owner: "worker", expectedVersion: claim.version, expectedGeneration: 1, disposition: { ...disposition, ownerMessage: ownerMessage as never } })
    expect(() => commit({ status: "lost", effectKey: "external-event:other" })).toThrow("owner message status is invalid")
    expect(() => commit({ status: "covered", effectKey: "" })).toThrow("owner message key is missing")
    expect(commit({ status: "covered", effectKey: "external-event:other" }).disposition?.ownerMessage).toEqual({ status: "covered", effectKey: "external-event:other" })
  })

  it("keeps an owner message saved for the owner's next message", () => {
    const eventRoot = root()
    const first = recordExternalEvent({ agent: "sanctuary", source: "guard", eventType: "health.observed", eventId: "owner-message-saved" }, { root: eventRoot })
    const claim = claimExternalEvent(first.recordPath, { owner: "worker", expectedVersion: first.version, expectedGeneration: 1 })
    const committed = commitExternalEventDisposition(first.recordPath, {
      owner: "worker", expectedVersion: claim.version, expectedGeneration: 1,
      disposition: { classifiedRevision: first.observationRevision, classification: "needs_attention", stewardPolicy: { kind: "none" }, decision: "ask", reason: "No chat sent it now.", nextWake: { kind: "on_change" }, careId: null, awaitId: null, actionRefs: [], verificationRefs: [], ownerMessage: { status: "saved", effectKey: "ordinary-owner:abc" } },
    })
    expect(committed.disposition?.ownerMessage).toEqual({ status: "saved", effectKey: "ordinary-owner:abc" })
  })

  it("rejects invalid claims, owners, retry policies, and await combinations", () => {
    const eventRoot = root()
    const first = recordExternalEvent({ agent: "sanctuary", source: "guard", eventType: "health.observed", eventId: "validation" }, { root: eventRoot })
    expect(() => claimExternalEvent(first.recordPath, { owner: "", expectedVersion: first.version, expectedGeneration: 1 })).toThrow(/claim is invalid/u)
    expect(() => claimExternalEvent(first.recordPath, { owner: "worker", leaseMs: 0, expectedVersion: first.version, expectedGeneration: 1 })).toThrow(/claim is invalid/u)
    const claim = claimExternalEvent(first.recordPath, { owner: "worker", expectedVersion: first.version, expectedGeneration: 1 })
    expect(() => claimExternalEvent(first.recordPath, { owner: "other", expectedVersion: claim.version, expectedGeneration: 1 })).toThrow(/already claimed/u)
    expect(() => commitExternalEventDisposition(first.recordPath, {
      owner: "other",
      expectedVersion: claim.version,
      expectedGeneration: 1,
      disposition: { classifiedRevision: first.observationRevision, classification: "expected", stewardPolicy: { kind: "current", key: "test", version: 1 }, decision: "silent", reason: "test", nextWake: { kind: "on_change" }, careId: null, awaitId: null, actionRefs: [], verificationRefs: [] },
    })).toThrow(/owner mismatch/u)
    expect(() => commitExternalEventDisposition(first.recordPath, {
      owner: "worker",
      expectedVersion: claim.version,
      expectedGeneration: 1,
      disposition: { classifiedRevision: first.observationRevision, classification: "expected", stewardPolicy: { kind: "current", key: "test", version: 1 }, decision: "silent", reason: "test", nextWake: { kind: "on_change" }, careId: null, awaitId: "unexpected", actionRefs: [], verificationRefs: [] },
    })).toThrow(/does not match/u)
    expect(() => failExternalEventAttempt(first.recordPath, { owner: "worker", expectedVersion: claim.version, expectedGeneration: 1, error: "failed", maxAttempts: 0 })).toThrow(/retry policy/u)
    expect(reconcileExternalEvent(first.recordPath)).toEqual(claim)
  })

  it("covers claim renewal, disposition, and input validation boundaries", () => {
    const eventRoot = root()
    for (const input of [
      { agent: "", source: "guard", eventType: "health", eventId: "id" },
      { agent: " sanctuary", source: "guard", eventType: "health", eventId: "id" },
      { agent: "sanctuary", source: "guard", eventType: "health", eventId: "id", evidence: ["x".repeat(4_097)] },
      { agent: "sanctuary", source: "guard", eventType: "health", eventId: "id", summary: "x".repeat(70_000) },
      { agent: "sanctuary", source: "guard", eventType: "health", eventId: "id", evidence: Array.from({ length: 32 }, () => "x".repeat(4_096)) },
    ]) expect(() => recordExternalEvent(input as any, { root: eventRoot })).toThrow()

    const first = recordExternalEvent({ agent: "sanctuary", source: "guard", eventType: "health", eventId: "bounds" }, { root: eventRoot })
    const claim = claimExternalEvent(first.recordPath, { owner: "worker", expectedVersion: first.version, expectedGeneration: 1 })
    expect(() => renewExternalEventClaim(first.recordPath, { owner: "worker", expectedGeneration: 2 })).toThrow("generation")
    expect(() => renewExternalEventClaim(first.recordPath, { owner: "worker", expectedGeneration: 1, leaseMs: 0 })).toThrow("renewal")
    expect(renewExternalEventClaim(first.recordPath, { owner: "worker", expectedGeneration: 1 })).toMatchObject({ claimOwner: "worker", claimExpiresAt: expect.any(String) })
    const base = { classifiedRevision: first.observationRevision, classification: "expected" as const, stewardPolicy: { kind: "current" as const, key: "test", version: 1 }, decision: "silent" as const, reason: "test", nextWake: { kind: "on_change" as const }, careId: null, awaitId: null, actionRefs: [], verificationRefs: [] }
    for (const disposition of [
      { ...base, stewardPolicy: { kind: "current", key: "test", version: Number.NaN } },
      { ...base, stewardPolicy: { kind: "current", key: "test", version: 0 } },
      { ...base, stewardPolicy: { kind: "invalid" } },
      { ...base, actionRefs: Array.from({ length: 33 }, () => "ref") },
      { ...base, verificationRefs: Array.from({ length: 33 }, () => "ref") },
      { ...base, actionRefs: ["x".repeat(513)] },
    ]) expect(() => commitExternalEventDisposition(first.recordPath, { owner: "worker", expectedVersion: claim.version, expectedGeneration: 1, disposition: disposition as any })).toThrow()
  })

  it.each([
    ["current", { kind: "current", key: "test", version: 1 }, [], []],
    ["none", { kind: "none" }, [], []],
  ] as const)("accepts a valid %s steward disposition with bounded receipt lists", (_label, stewardPolicy, actionRefs, verificationRefs) => {
    const first = recordExternalEvent({ agent: "sanctuary", source: "guard", eventType: "health", eventId: `valid-${_label}` }, { root: root() })
    const claim = claimExternalEvent(first.recordPath, { owner: "worker", expectedVersion: first.version, expectedGeneration: 1 })
    expect(commitExternalEventDisposition(first.recordPath, {
      owner: "worker", expectedVersion: claim.version, expectedGeneration: 1,
      disposition: { classifiedRevision: first.observationRevision, classification: "expected", stewardPolicy, decision: "silent", reason: "quiet", nextWake: { kind: "on_change" }, careId: null, awaitId: null, actionRefs: [...actionRefs], verificationRefs: [...verificationRefs] },
    })).toMatchObject({ executionState: "handled" })
  })

  it.each([
    ["non-integer policy", { stewardPolicy: { kind: "current", key: "test", version: Number.NaN } }],
    ["zero policy", { stewardPolicy: { kind: "current", key: "test", version: 0 } }],
    ["too many action receipts", { actionRefs: Array.from({ length: 33 }, () => "action") }],
    ["too many verification receipts", { verificationRefs: Array.from({ length: 33 }, () => "verification") }],
  ] as const)("rejects %s in an independently claimed event", (_label, override) => {
    const first = recordExternalEvent({ agent: "sanctuary", source: "guard", eventType: "health", eventId: `invalid-${_label}` }, { root: root() })
    const claim = claimExternalEvent(first.recordPath, { owner: "worker", expectedVersion: first.version, expectedGeneration: 1 })
    const base = { classifiedRevision: first.observationRevision, classification: "expected" as const, stewardPolicy: { kind: "current" as const, key: "test", version: 1 }, decision: "silent" as const, reason: "quiet", nextWake: { kind: "on_change" as const }, careId: null, awaitId: null, actionRefs: [], verificationRefs: [] }
    expect(() => commitExternalEventDisposition(first.recordPath, { owner: "worker", expectedVersion: claim.version, expectedGeneration: 1, disposition: { ...base, ...override } as any })).toThrow()
  })

  it("preserves compacted retention while fencing a changed running observation", () => {
    const eventRoot = root()
    const first = recordExternalEvent({ agent: "sanctuary", source: "guard", eventType: "health.observed", eventId: "retained-running", observationRevision: "rev-1" }, { root: eventRoot })
    claimExternalEvent(first.recordPath, { owner: "worker", expectedVersion: first.version, expectedGeneration: 1 })
    const running = readExternalEventRecord(first.recordPath)
    fs.writeFileSync(first.recordPath, JSON.stringify({
      ...running,
      retentionSummary: {
        compactedHandledCount: 2,
        oldestCompactedAt: "2026-08-20T00:00:00.000Z",
        newestCompactedAt: "2026-08-21T00:00:00.000Z",
        digest: "retained",
      },
    }))

    expect(recordExternalEvent({ agent: "sanctuary", source: "guard", eventType: "health.observed", eventId: "retained-running", observationRevision: "rev-2" }, { root: eventRoot }))
      .toMatchObject({ pendingObservation: { observationRevision: "rev-2" }, retentionSummary: { compactedHandledCount: 2 } })
  })

  it("binds a privileged failsafe exactly once and rejects changed or invalid bindings", () => {
    const eventRoot = root()
    const ordinarySeed = recordExternalEvent({ agent: "sanctuary", source: "guard", eventType: "usenet.protective_action", eventId: "spend" }, { root: eventRoot })
    const recordPath = path.join(eventRoot, "sanctuary", "sanctuary-usenet", "spend.json")
    fs.mkdirSync(path.dirname(recordPath), { recursive: true })
    const privileged = { ...ordinarySeed, source: "sanctuary-usenet", recordPath, privilegedProtectiveAction: { action: "sabnzbd.pause", actionReceipt: "receipt", transitionId: "transition", critical: true, createdAt: "2026-08-29T00:00:00.000Z", expiresAt: "2026-08-30T00:00:00.000Z", verification: { verified: true, digest: "d".repeat(64), observedAt: "2026-08-29T00:00:00.000Z" } } }
    fs.writeFileSync(recordPath, JSON.stringify(privileged))
    expect(() => bindPrivilegedFailsafeArtifact(recordPath, { artifactId: "bad", verificationRef: "verified" })).toThrow("artifact id")
    expect(() => bindPrivilegedFailsafeArtifact(recordPath, { artifactId: "a".repeat(64), verificationRef: " " })).toThrow("reference")
    expect(() => bindPrivilegedFailsafeArtifact(recordPath, { artifactId: "a".repeat(64), verificationRef: "verified", recordedAt: "bad" })).toThrow("recorded time")
    const bound = bindPrivilegedFailsafeArtifact(recordPath, { artifactId: "a".repeat(64), verificationRef: "verified", recordedAt: "2026-08-29T01:00:00.000Z" })
    expect(bound.privilegedFailsafe?.artifactId).toBe("a".repeat(64))
    expect(bindPrivilegedFailsafeArtifact(recordPath, { artifactId: "a".repeat(64), verificationRef: "verified" })).toMatchObject({ version: bound.version })
    expect(() => bindPrivilegedFailsafeArtifact(recordPath, { artifactId: "b".repeat(64), verificationRef: "verified" })).toThrow("binding changed")
    const ordinary = recordExternalEvent({ agent: "sanctuary", source: "guard", eventType: "health", eventId: "ordinary" }, { root: eventRoot })
    expect(() => bindPrivilegedFailsafeArtifact(ordinary.recordPath, { artifactId: "a".repeat(64), verificationRef: "verified" })).toThrow("privileged")

    const preseededPath = externalEventRecordPath(eventRoot, { agent: "sanctuary", source: "sanctuary-usenet", eventId: "preseeded" })
    fs.writeFileSync(preseededPath, JSON.stringify({ ...privileged, eventId: "preseeded", recordPath: preseededPath, evidence: [`system failsafe artifact: ${"c".repeat(64)}`], privilegedFailsafe: undefined }))
    expect(bindPrivilegedFailsafeArtifact(preseededPath, { artifactId: "c".repeat(64), verificationRef: "checked" }).evidence).toContain("protective state verification: checked")

    const fullPath = externalEventRecordPath(eventRoot, { agent: "sanctuary", source: "sanctuary-usenet", eventId: "full" })
    fs.writeFileSync(fullPath, JSON.stringify({ ...privileged, eventId: "full", recordPath: fullPath, evidence: Array.from({ length: 32 }, (_, index) => `evidence-${index}`), privilegedFailsafe: undefined }))
    expect(() => bindPrivilegedFailsafeArtifact(fullPath, { artifactId: "d".repeat(64), verificationRef: "checked" })).toThrow("evidence exceeds")
  })

  it("advances every exact Await-bound status and ignores corrupt or unrelated rows", () => {
    const eventRoot = root()
    const first = recordExternalEvent({ agent: "sanctuary", source: "guard", eventType: "credit", eventId: "bulk-await" }, { root: eventRoot })
    const claim = claimExternalEvent(first.recordPath, { owner: "worker", expectedVersion: first.version, expectedGeneration: 1 })
    commitExternalEventDisposition(first.recordPath, { owner: "worker", expectedVersion: claim.version, expectedGeneration: 1, disposition: { classifiedRevision: first.observationRevision, classification: "snoozed", stewardPolicy: { kind: "none" }, decision: "silent", reason: "wait", nextWake: { kind: "at", at: "2026-09-01T00:00:00.000Z" }, careId: null, awaitId: "wake", actionRefs: [], verificationRefs: [] } })
    const corruptPath = path.join(eventRoot, "sanctuary", "guard", "corrupt.json")
    fs.writeFileSync(corruptPath, "bad")
    expect(advanceExternalEventsFromAwait(eventRoot, "other", "wake")).toEqual([])
    expect(advanceExternalEventsFromAwait(eventRoot, "sanctuary", "wake")).toEqual([expect.objectContaining({ executionState: "queued" })])
  })

  it.each([
    ["on_escalation", "escalated", true],
    ["on_escalation", "changed", false],
    ["on_recovery", "recovered", true],
    ["on_recovery", "changed", false],
    ["at", "changed", false],
  ] as const)("evaluates %s wake predicates against %s evidence", (kind, transition, shouldWake) => {
    const eventRoot = root()
    const eventId = `${kind}-${transition}`
    const first = recordExternalEvent({ agent: "sanctuary", source: "guard", eventType: "health.observed", eventId, observationRevision: "rev-1" }, { root: eventRoot })
    const claim = claimExternalEvent(first.recordPath, { owner: "worker", expectedVersion: first.version, expectedGeneration: 1 })
    const nextWake = kind === "at" ? { kind, at: "2026-08-30T17:00:00.000Z" } : { kind }
    commitExternalEventDisposition(first.recordPath, {
      owner: "worker",
      expectedVersion: claim.version,
      expectedGeneration: 1,
      disposition: {
        classifiedRevision: "rev-1",
        classification: "expected",
        stewardPolicy: { kind: "current", key: "service:test", version: 1 },
        decision: "silent",
        reason: "Predicate coverage.",
        nextWake,
        careId: null,
        awaitId: kind === "at" ? "await-test" : null,
        actionRefs: [],
        verificationRefs: [],
      },
    })
    const observed = recordExternalEvent({ agent: "sanctuary", source: "guard", eventType: "health.observed", eventId, observationRevision: "rev-2", transition }, { root: eventRoot })
    expect(observed.shouldWake).toBe(shouldWake)
  })

  describe("recovery without a model turn", () => {
    const base = { agent: "sanctuary", source: "sanctuary-health", eventType: "health.observed" }
    const disposeSilently = (recordPath: string) => {
      const current = readExternalEventRecord(recordPath)
      const claim = claimExternalEvent(recordPath, { owner: "worker", expectedVersion: current.version, expectedGeneration: current.generation })
      commitExternalEventDisposition(recordPath, {
        owner: "worker", expectedVersion: claim.version, expectedGeneration: current.generation,
        disposition: { classifiedRevision: current.observationRevision, classification: "needs_attention", stewardPolicy: { kind: "none" }, decision: "silent", reason: "seen", nextWake: { kind: "on_change" }, careId: null, awaitId: null, actionRefs: [], verificationRefs: [] },
      })
    }

    it("settles the recovery of an incident the owner never heard about", () => {
      const eventRoot = root()
      const opened = recordExternalEvent({ ...base, eventId: "notification:1", observationRevision: "rev-1", transition: "opened" }, { root: eventRoot })
      disposeSilently(opened.recordPath)
      const recovered = recordExternalEvent({ ...base, eventId: "notification:1", observationRevision: "rev-2", transition: "recovered" }, { root: eventRoot })
      expect(recovered).toMatchObject({ shouldWake: false, executionState: "handled", generation: 1, disposition: null })
      // The same outage text returning is a new outage and wakes again.
      const reopened = recordExternalEvent({ ...base, eventId: "notification:1", observationRevision: "rev-1", transition: "opened" }, { root: eventRoot })
      expect(reopened).toMatchObject({ shouldWake: true, generation: 2 })
    })

    it("settles a recovery that arrives while the opening wake is still queued or dead-lettered", () => {
      const eventRoot = root()
      recordExternalEvent({ ...base, eventId: "endpoint:a", observationRevision: "rev-1", transition: "opened" }, { root: eventRoot })
      const recovered = recordExternalEvent({ ...base, eventId: "endpoint:a", observationRevision: "rev-2", transition: "recovered" }, { root: eventRoot })
      expect(recovered).toMatchObject({ shouldWake: false, executionState: "handled", claimOwner: null, attemptCount: 0, disposition: null })
      const reopened = recordExternalEvent({ ...base, eventId: "endpoint:a", observationRevision: "rev-3", transition: "opened" }, { root: eventRoot })
      expect(reopened).toMatchObject({ shouldWake: true, executionState: "received", generation: 2 })
    })

    it("still wakes once to tell the owner an incident they were told about is resolved", () => {
      const eventRoot = root()
      const opened = recordExternalEvent({ ...base, eventId: "disk:1", observationRevision: "rev-1", transition: "opened" }, { root: eventRoot })
      const claim = claimExternalEvent(opened.recordPath, { owner: "worker", expectedVersion: opened.version, expectedGeneration: 1 })
      commitExternalEventDisposition(opened.recordPath, {
        owner: "worker", expectedVersion: claim.version, expectedGeneration: 1,
        disposition: { classifiedRevision: "rev-1", classification: "needs_attention", stewardPolicy: { kind: "none" }, decision: "report", reason: "told the owner", nextWake: { kind: "on_change" }, careId: null, awaitId: null, actionRefs: [], verificationRefs: [], ownerMessage: { status: "sent", effectKey: "k" } },
      })
      const recovered = recordExternalEvent({ ...base, eventId: "disk:1", observationRevision: "rev-2", transition: "recovered" }, { root: eventRoot })
      expect(recovered).toMatchObject({ shouldWake: true, executionState: "received", generation: 2 })
    })
  })

  describe("stale undispatched aging and explicit dead-lettering", () => {
    it("preserves receivedAt across unchanged duplicates and marks 30-day unattempted receipts stale", () => {
      const eventRoot = root()
      const openedAt = "2026-09-11T00:00:00.000Z"
      const duplicateAt = "2026-10-10T00:00:00.000Z"
      const first = recordExternalEvent({
        agent: "missing-agent",
        source: "sanctuary-health",
        eventType: "health.observed",
        eventId: "endpoint:https://example.test/health",
        observationRevision: "rev-1",
      }, { root: eventRoot, now: () => openedAt })
      const duplicate = recordExternalEvent({
        agent: "missing-agent",
        source: "sanctuary-health",
        eventType: "health.observed",
        eventId: "endpoint:https://example.test/health",
        observationRevision: "rev-1",
      }, { root: eventRoot, now: () => duplicateAt })

      expect(duplicate).toMatchObject({
        receivedAt: openedAt,
        updatedAt: duplicateAt,
        duplicateCount: 1,
        attemptCount: 0,
        executionState: "received",
      })
      expect(isExternalEventUndispatchedStale(duplicate, Date.parse(openedAt) + UNDISPATCHED_EXTERNAL_EVENT_MAX_AGE_MS - 1)).toBe(false)
      expect(isExternalEventUndispatchedStale(duplicate, Date.parse(openedAt) + UNDISPATCHED_EXTERNAL_EVENT_MAX_AGE_MS)).toBe(true)
      expect(isExternalEventUndispatchedStale(duplicate, Date.parse(openedAt) + 1_000, 1_000)).toBe(true)
      expect(isExternalEventUndispatchedStale({ ...duplicate, attemptCount: 1 }, Date.parse(openedAt) + UNDISPATCHED_EXTERNAL_EVENT_MAX_AGE_MS)).toBe(false)
      expect(isExternalEventUndispatchedStale({ ...duplicate, executionState: "queued" }, Date.parse(openedAt) + UNDISPATCHED_EXTERNAL_EVENT_MAX_AGE_MS)).toBe(false)
      expect(isExternalEventUndispatchedStale({ ...duplicate, receivedAt: "not-a-date", updatedAt: openedAt }, Date.parse(openedAt) + UNDISPATCHED_EXTERNAL_EVENT_MAX_AGE_MS)).toBe(true)
      expect(isExternalEventUndispatchedStale({ ...duplicate, receivedAt: "not-a-date", updatedAt: "also-bad" }, Date.parse(openedAt) + UNDISPATCHED_EXTERNAL_EVENT_MAX_AGE_MS)).toBe(false)
      expect(first.receivedAt).toBe(openedAt)
    })

    it("dead-letters an active receipt once with a clear reason and rejects terminal or invalid calls", () => {
      const eventRoot = root()
      const opened = recordExternalEvent({
        agent: "missing-agent",
        source: "sanctuary-health",
        eventType: "health.observed",
        eventId: "endpoint:https://example.test/health",
        observationRevision: "rev-1",
      }, { root: eventRoot, now: () => "2026-09-11T00:00:00.000Z" })

      expect(() => deadLetterExternalEvent(opened.recordPath, {
        expectedVersion: opened.version,
        expectedGeneration: opened.generation,
        reason: "   ",
      })).toThrow(/nonempty/u)

      const dead = deadLetterExternalEvent(opened.recordPath, {
        expectedVersion: opened.version,
        expectedGeneration: opened.generation,
        reason: 'agent "missing-agent" has no bundle or home on this machine',
      })
      expect(dead).toMatchObject({
        executionState: "dead_letter",
        attemptCount: 0,
        claimOwner: null,
        claimExpiresAt: null,
        nextAttemptAt: null,
        lastError: 'agent "missing-agent" has no bundle or home on this machine',
        shouldWake: false,
      })
      expect(dead.failureProvenance).toBeUndefined()
      expect(dead.recoveryGrant).toBeUndefined()
      expect(listExternalEventStatus(eventRoot)).toEqual([expect.objectContaining({
        eventId: "endpoint:https://example.test/health",
        executionState: "dead_letter",
        undispatched: false,
        lastError: 'agent "missing-agent" has no bundle or home on this machine',
      })])

      // Unchanged duplicates leave the explicitly dead-lettered receipt terminal without waking.
      const unchanged = recordExternalEvent({
        agent: "missing-agent",
        source: "sanctuary-health",
        eventType: "health.observed",
        eventId: "endpoint:https://example.test/health",
        observationRevision: "rev-1",
      }, { root: eventRoot, now: () => "2026-11-11T00:00:00.000Z" })
      expect(unchanged).toMatchObject({ executionState: "dead_letter", shouldWake: false })

      expect(() => deadLetterExternalEvent(opened.recordPath, {
        expectedVersion: unchanged.version,
        expectedGeneration: unchanged.generation,
        reason: "duplicate dead-letter",
      })).toThrow(/terminal/u)

      // Handled receipts are also terminal and cannot be dead-lettered.
      const handledSeed = recordExternalEvent({
        agent: "sanctuary",
        source: "guard",
        eventType: "health.observed",
        eventId: "already-handled",
        observationRevision: "rev-1",
      }, { root: eventRoot, now: () => "2026-09-11T00:00:00.000Z" })
      const claim = claimExternalEvent(handledSeed.recordPath, {
        owner: "worker",
        expectedVersion: handledSeed.version,
        expectedGeneration: handledSeed.generation,
      })
      const handled = commitExternalEventDisposition(handledSeed.recordPath, {
        owner: "worker",
        expectedVersion: claim.version,
        expectedGeneration: claim.generation,
        disposition: {
          classifiedRevision: "rev-1",
          classification: "expected",
          stewardPolicy: { kind: "none" },
          decision: "silent",
          reason: "handled",
          nextWake: { kind: "on_change" },
          careId: null,
          awaitId: null,
          actionRefs: [],
          verificationRefs: [],
        },
      })
      expect(() => deadLetterExternalEvent(handled.recordPath, {
        expectedVersion: handled.version,
        expectedGeneration: handled.generation,
        reason: "must reject handled",
      })).toThrow(/terminal/u)
    })
  })
})
