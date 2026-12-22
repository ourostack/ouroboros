import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { beforeEach, describe, expect, it, vi } from "vitest"

const mockEmitNervesEvent = vi.hoisted(() => vi.fn())

vi.mock("../../nerves/runtime", () => ({
  emitNervesEvent: (...args: any[]) => mockEmitNervesEvent(...args),
}))

import {
  AUTONOMY_BUDGET_DEFAULT_POLICY,
  autonomyBudgetStatePath,
  autonomyReceiptsDir,
  readAutonomyBudgetState,
  readAutonomyStormBreakers,
  recordAutonomyFailure,
  reserveAutonomyBudget,
} from "../../heart/autonomy-budget"

function tempAgentRoot(): string {
  return fs.mkdtempSync(path.join(os.tmpdir(), "ouro-autonomy-budget-"))
}

function baseRequest(overrides: Record<string, unknown> = {}) {
  return {
    agent: "slugger",
    triggerType: "recovery",
    sourceKind: "sense",
    senseOrHabit: "bluebubbles",
    target: { messageGuid: "msg-1", transcript: "never store this" },
    idempotencyKey: "bb-recovery:msg-1",
    now: "2026-07-09T17:00:00.000Z",
    ...overrides,
  } as const
}

describe("autonomy budget", () => {
  beforeEach(() => {
    mockEmitNervesEvent.mockReset()
  })

  it("allows a first recovery reservation and stores only content-free budget state", () => {
    const agentRoot = tempAgentRoot()

    const decision = reserveAutonomyBudget(agentRoot, baseRequest())

    expect(decision).toMatchObject({
      allowed: true,
      status: "allowed",
      actor: "agent-runnable",
      triggerType: "recovery",
      sourceKind: "sense",
      senseOrHabit: "bluebubbles",
    })
    const state = readAutonomyBudgetState(agentRoot)
    expect(state.reservations).toHaveLength(1)
    expect(state.reservations[0]).toMatchObject({
      agent: "slugger",
      triggerType: "recovery",
      sourceKind: "sense",
      senseOrHabit: "bluebubbles",
      contentStored: false,
    })
    expect(fs.readFileSync(autonomyBudgetStatePath(agentRoot), "utf-8")).not.toContain("never store this")
    expect(mockEmitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "heart.autonomy_budget_allowed",
      component: "heart",
    }))
  })

  it("never blocks a new trigger for how many came before it", () => {
    const agentRoot = tempAgentRoot()
    for (let index = 0; index < 50; index++) {
      expect(reserveAutonomyBudget(agentRoot, baseRequest({
        idempotencyKey: `bb-recovery:msg-${index}`,
        target: { messageGuid: `msg-${index}` },
      })).allowed).toBe(true)
    }
  })

  it("forgets triggers and failures too old to matter, so its file stays small", () => {
    const agentRoot = tempAgentRoot()
    for (let day = 1; day <= 5; day++) {
      const now = `2026-07-0${day}T17:00:00.000Z`
      expect(reserveAutonomyBudget(agentRoot, baseRequest({ idempotencyKey: `day-${day}`, now }))).toMatchObject({ allowed: true })
      recordAutonomyFailure(agentRoot, {
        ...baseRequest(), provider: "p", normalizedErrorName: "E", normalizedErrorCode: "c", codeLocation: "l", idempotencyBucket: "b", occurredAt: now,
      })
    }
    const state = readAutonomyBudgetState(agentRoot)
    expect(state.reservations.map((row) => row.idempotencyKey)).toEqual(["day-5"])
    expect(state.failures).toHaveLength(1)
  })

  it("deduplicates idempotency keys within their ttl and writes a skipped receipt", () => {
    const agentRoot = tempAgentRoot()
    expect(reserveAutonomyBudget(agentRoot, baseRequest()).allowed).toBe(true)

    const duplicate = reserveAutonomyBudget(agentRoot, baseRequest({
      now: "2026-07-09T17:02:00.000Z",
    }))

    expect(duplicate).toMatchObject({
      allowed: false,
      status: "duplicate",
      actor: "agent-runnable",
      reason: "duplicate trigger suppressed",
    })
    expect(readAutonomyBudgetState(agentRoot).reservations).toHaveLength(1)
    const receiptPath = path.join(autonomyReceiptsDir(agentRoot), `${duplicate.receiptId}.json`)
    expect(fs.existsSync(receiptPath)).toBe(true)
    expect(fs.statSync(receiptPath).mode & 0o777).toBe(0o600)
  })

  it("creates receipts privately before chmod and normalizes byte-identical legacy rewrites", () => {
    const source = fs.readFileSync("src/heart/autonomy-budget.ts", "utf8")
    expect(source).toContain('{ encoding: "utf-8", mode: 0o600 }')

    const agentRoot = tempAgentRoot()
    expect(reserveAutonomyBudget(agentRoot, baseRequest()).allowed).toBe(true)
    const request = baseRequest({ now: "2026-07-09T17:02:00.000Z" })
    const duplicate = reserveAutonomyBudget(agentRoot, request)
    const receiptPath = path.join(autonomyReceiptsDir(agentRoot), `${duplicate.receiptId}.json`)
    const original = fs.readFileSync(receiptPath)
    fs.chmodSync(receiptPath, 0o644)

    expect(reserveAutonomyBudget(agentRoot, request).receiptId).toBe(duplicate.receiptId)
    expect(fs.readFileSync(receiptPath)).toEqual(original)
    expect(fs.statSync(receiptPath).mode & 0o777).toBe(0o600)
  })

  it("treats malformed budget and storm state as empty without leaking content", () => {
    const agentRoot = tempAgentRoot()
    fs.mkdirSync(path.dirname(autonomyBudgetStatePath(agentRoot)), { recursive: true })
    fs.writeFileSync(autonomyBudgetStatePath(agentRoot), "{not-json with secret text}", "utf-8")
    fs.writeFileSync(path.join(agentRoot, "state", "autonomy", "storm-breakers.jsonl"), [
      "{bad-json with secret text}",
      JSON.stringify({ schemaVersion: 1, contentStored: true, fingerprint: "ignored" }),
      "",
    ].join("\n"), "utf-8")

    expect(readAutonomyBudgetState(agentRoot).reservations).toEqual([])
    expect(readAutonomyStormBreakers(agentRoot)).toEqual([])
    const allowed = reserveAutonomyBudget(agentRoot, baseRequest({
      storm: {
        agent: "slugger",
        triggerType: "recovery",
        sourceKind: "sense",
        senseOrHabit: "bluebubbles",
        provider: "minimax",
        target: { messageGuid: "msg-1", transcript: "never store this" },
        normalizedErrorName: "TimeoutError",
        normalizedErrorCode: "ETIMEDOUT",
        codeLocation: "bluebubbles/recovery",
        idempotencyBucket: "bb-recovery",
      },
    }))

    expect(allowed.allowed).toBe(true)
    expect(fs.readFileSync(autonomyBudgetStatePath(agentRoot), "utf-8")).not.toContain("never store this")
  })

  it("normalizes parseable malformed state and uses current time when no timestamp is supplied", () => {
    const agentRoot = tempAgentRoot()
    fs.mkdirSync(path.dirname(autonomyBudgetStatePath(agentRoot)), { recursive: true })
    fs.writeFileSync(autonomyBudgetStatePath(agentRoot), JSON.stringify({
      updatedAt: 123,
      reservations: "not-an-array",
      failures: "not-an-array",
    }), "utf-8")

    expect(readAutonomyBudgetState(agentRoot)).toEqual(expect.objectContaining({
      schemaVersion: 1,
      reservations: [],
      failures: [],
    }))
    expect(reserveAutonomyBudget(agentRoot, {
      ...baseRequest({
        idempotencyKey: "bb-recovery:no-now",
        target: { messageGuid: "no-now" },
      }),
      now: undefined,
    }).allowed).toBe(true)
  })

  it("deduplicates habit idempotency keys with the habit ttl", () => {
    const agentRoot = tempAgentRoot()
    const request = {
      agent: "slugger",
      triggerType: "habit" as const,
      sourceKind: "private-runtime" as const,
      senseOrHabit: "rsvp",
      target: { habitName: "rsvp", body: "never store habit text" },
      idempotencyKey: "habit:rsvp:2026-07-09",
      now: "2026-07-09T17:00:00.000Z",
    }
    expect(reserveAutonomyBudget(agentRoot, request).allowed).toBe(true)

    const duplicate = reserveAutonomyBudget(agentRoot, {
      ...request,
      now: "2026-07-10T16:59:00.000Z",
    })

    expect(duplicate.status).toBe("duplicate")
    expect(fs.readFileSync(path.join(autonomyReceiptsDir(agentRoot), `${duplicate.receiptId}.json`), "utf-8")).not.toContain("never store habit text")
  })

  it("marks failed reservations retryable and keeps the attempted turn", () => {
    const agentRoot = tempAgentRoot()
    const failure = {
      agent: "slugger",
      triggerType: "recovery" as const,
      sourceKind: "sense" as const,
      senseOrHabit: "bluebubbles",
      provider: "minimax",
      target: { messageGuid: "retry-me", transcript: "do not store retry text" },
      normalizedErrorName: "TimeoutError",
      normalizedErrorCode: "ETIMEDOUT",
      codeLocation: "bluebubbles/recovery",
      idempotencyBucket: "bb-recovery",
    }
    expect(reserveAutonomyBudget(agentRoot, baseRequest({
      idempotencyKey: "bb-recovery:retry-me",
      target: failure.target,
    })).allowed).toBe(true)
    expect(reserveAutonomyBudget(agentRoot, baseRequest({
      idempotencyKey: "bb-recovery:unrelated",
      target: { messageGuid: "unrelated", transcript: "do not store retry text" },
    })).allowed).toBe(true)

    recordAutonomyFailure(agentRoot, { ...failure, occurredAt: "2026-07-09T17:01:00.000Z" })
    const retry = reserveAutonomyBudget(agentRoot, baseRequest({
      idempotencyKey: "bb-recovery:retry-me",
      target: failure.target,
      now: "2026-07-09T17:02:00.000Z",
    }))

    const state = readAutonomyBudgetState(agentRoot)
    expect(retry.allowed).toBe(true)
    expect(state.reservations).toHaveLength(3)
    expect(state.reservations[0]).toEqual(expect.objectContaining({ status: "failed" }))
    expect(state.reservations[1]).toEqual(expect.objectContaining({ status: "reserved" }))
    expect(JSON.stringify(state)).not.toContain("do not store retry text")
  })

  it("blocks only matching storm fingerprints after repeated failures and expires the block", () => {
    const agentRoot = tempAgentRoot()
    const failure = {
      agent: "slugger",
      triggerType: "recovery" as const,
      sourceKind: "sense" as const,
      senseOrHabit: "bluebubbles",
      provider: "minimax",
      target: { chat: "chat-1", transcript: "do not store storm text" },
      normalizedErrorName: "TimeoutError",
      normalizedErrorCode: "ETIMEDOUT",
      codeLocation: "bluebubbles/recovery",
      idempotencyBucket: "bb-recovery",
    }
    recordAutonomyFailure(agentRoot, { ...failure, occurredAt: "2026-07-09T17:00:00.000Z" })
    recordAutonomyFailure(agentRoot, { ...failure, occurredAt: "2026-07-09T17:04:00.000Z" })
    recordAutonomyFailure(agentRoot, { ...failure, occurredAt: "2026-07-09T17:08:00.000Z" })

    const blocked = reserveAutonomyBudget(agentRoot, baseRequest({
      target: { chat: "chat-1", transcript: "do not store storm text" },
      idempotencyKey: "bb-recovery:storm",
      now: "2026-07-09T17:09:00.000Z",
      storm: failure,
    }))
    const differentTarget = reserveAutonomyBudget(agentRoot, baseRequest({
      target: { chat: "chat-2", transcript: "do not store storm text" },
      idempotencyKey: "bb-recovery:other-chat",
      now: "2026-07-09T17:09:00.000Z",
      storm: { ...failure, target: { chat: "chat-2", transcript: "do not store storm text" } },
    }))
    const expired = reserveAutonomyBudget(agentRoot, baseRequest({
      target: { chat: "chat-1", transcript: "do not store storm text" },
      idempotencyKey: "bb-recovery:storm-expired",
      now: "2026-07-09T17:39:01.000Z",
      storm: failure,
    }))
    const breaker = readAutonomyStormBreakers(agentRoot)[0]!
    fs.appendFileSync(path.join(agentRoot, "state", "autonomy", "storm-breakers.jsonl"), `${JSON.stringify({
      ...breaker,
      blockedAt: "2026-07-09T17:08:30.000Z",
      blockedUntil: "2026-07-09T17:38:30.000Z",
    })}\n`, "utf-8")
    const sortedBreakerBlock = reserveAutonomyBudget(agentRoot, baseRequest({
      target: { chat: "chat-1", transcript: "do not store storm text" },
      idempotencyKey: "bb-recovery:storm-sorted",
      now: "2026-07-09T17:09:30.000Z",
      storm: failure,
    }))

    expect(readAutonomyStormBreakers(agentRoot)).toHaveLength(2)
    expect(blocked).toMatchObject({
      allowed: false,
      status: "blocked",
      reason: expect.stringContaining("storm breaker active"),
    })
    expect(sortedBreakerBlock.allowed).toBe(false)
    expect(differentTarget.allowed).toBe(true)
    expect(expired.allowed).toBe(true)
    expect(fs.readFileSync(path.join(agentRoot, "state", "autonomy", "storm-breakers.jsonl"), "utf-8")).not.toContain("do not store storm text")
  })
})
