import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { afterEach, describe, expect, it, vi } from "vitest"

import {
  addEvolutionEvidence,
  appendEvolutionTraceEvent,
  blockEvolutionCase,
  checkEvolutionCaseOpen,
  closeEvolutionCase,
  createEvolutionCase,
  deferEvolutionCase,
  findOpenEvolutionCaseByFrictionSignature,
  listEvolutionCases,
  listOpenEvolutionCases,
  nextEvolutionActionForStatus,
  readEvolutionCase,
  readEvolutionTrace,
  recordEvolutionDecision,
  recordEvolutionDelegation,
  recordEvolutionDelivery,
  recordEvolutionRatification,
  recordEvolutionVerification,
  summarizeOpenEvolutionCases,
} from "../../arc/evolution"

const tempDirs: string[] = []

function makeAgentRoot(): string {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "evolution-"))
  tempDirs.push(dir)
  return dir
}

function casePath(agentRoot: string, id: string): string {
  return path.join(agentRoot, "arc", "evolution", "cases", `${id}.json`)
}

function tracePath(agentRoot: string, id: string): string {
  return path.join(agentRoot, "arc", "evolution", "traces", `${id}.jsonl`)
}

function baseCaseInput() {
  return {
    title: "Desk semantic fallback",
    problemStatement: "Desk search falls back to lexical results",
    desiredBehavior: "Semantic search is either available or explains its degraded mode",
    origin: {
      kind: "mcp" as const,
      label: "codex desk_search",
      locator: "mcp://desk/desk_search",
    },
    evidenceRefs: [
      {
        kind: "desk_friction" as const,
        locator: "/Users/owner/desk/ouro-evolution-loop/_friction/2026-05-23-desk-semantic-search-fallback.md",
        capturedAt: "2026-05-23T20:00:00.000Z",
        redaction: "none" as const,
        reason: "Records semantic_unavailable true after app restart",
      },
    ],
    frictionSignature: "desk-search:semantic-unavailable",
    packetId: "pkt-1",
    obligationId: "obl-1",
  }
}

afterEach(() => {
  vi.restoreAllMocks()
  for (const dir of tempDirs.splice(0)) {
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

describe("evolution case store", () => {
  it("creates a case with bundle storage and a trace event, and no authority table or budget", () => {
    const agentRoot = makeAgentRoot()
    const now = vi.spyOn(Date.prototype, "toISOString")
    now.mockReturnValueOnce("2026-05-23T20:00:00.000Z")
      .mockReturnValueOnce("2026-05-23T20:00:00.000Z")
      .mockReturnValueOnce("2026-05-23T20:00:00.000Z")

    const created = createEvolutionCase(agentRoot, baseCaseInput())

    expect(created.id).toMatch(/^evo-/)
    expect(created.status).toBe("noticed")
    expect(created).not.toHaveProperty("budget")
    expect(created).not.toHaveProperty("authority")
    expect(created.packetId).toBe("pkt-1")
    expect(created.obligationId).toBe("obl-1")
    expect(fs.existsSync(casePath(agentRoot, created.id))).toBe(true)
    expect(fs.existsSync(tracePath(agentRoot, created.id))).toBe(true)

    const trace = readEvolutionTrace(agentRoot, created.id)
    expect(trace.map((event) => event.type)).toEqual(["noticed"])
    expect(trace[0]).toMatchObject({
      caseId: created.id,
      type: "noticed",
      reason: "case created",
    })
  })

  it("allows a minimal case without optional evidence, packet, obligation, or friction bindings", () => {
    const agentRoot = makeAgentRoot()
    const created = createEvolutionCase(agentRoot, {
      title: "Minimal capture",
      problemStatement: "A raw observation needs a durable case",
      desiredBehavior: "The case exists before downstream binding is known",
      origin: {
        kind: "session",
        label: "manual notice",
        locator: "session://current",
      },
    })

    expect(created.evidenceRefs).toEqual([])
    expect(created.packetId).toBeUndefined()
    expect(created.obligationId).toBeUndefined()
    expect(created.frictionSignature).toBeUndefined()
  })

  it("lists only valid cases, omits malformed JSON, and summarizes open cases", () => {
    const agentRoot = makeAgentRoot()
    const first = createEvolutionCase(agentRoot, baseCaseInput())
    const second = createEvolutionCase(agentRoot, {
      ...baseCaseInput(),
      title: "Premature handoff",
      frictionSignature: "workflow:premature-handoff",
    })
    closeEvolutionCase(agentRoot, second.id, {
      reason: "Superseded by shared-skill update",
      ratification: {
        destination: "none_needed",
        locator: "case://none",
        landedAt: "2026-05-23T20:05:00.000Z",
        reason: "No durable lesson needed for this synthetic case",
      },
    })

    fs.writeFileSync(path.join(agentRoot, "arc", "evolution", "cases", "bad.json"), "{bad", "utf-8")

    expect(listEvolutionCases(agentRoot).map((item) => item.id).sort()).toEqual([first.id, second.id].sort())
    expect(listOpenEvolutionCases(agentRoot).map((item) => item.id)).toEqual([first.id])
    expect(summarizeOpenEvolutionCases(agentRoot)).toEqual([
      {
        id: first.id,
        title: "Desk semantic fallback",
        status: "noticed",
        nextAction: "scope the case",
      },
    ])
  })

  it("finds open cases by friction signature and ignores terminal matches", () => {
    const agentRoot = makeAgentRoot()
    const open = createEvolutionCase(agentRoot, baseCaseInput())
    const terminal = createEvolutionCase(agentRoot, {
      ...baseCaseInput(),
      title: "Closed duplicate",
      frictionSignature: "closed-signature",
    })
    blockEvolutionCase(agentRoot, terminal.id, { reason: "No authority" })

    expect(findOpenEvolutionCaseByFrictionSignature(agentRoot, "desk-search:semantic-unavailable")?.id).toBe(open.id)
    expect(findOpenEvolutionCaseByFrictionSignature(agentRoot, "closed-signature")).toBeNull()
    expect(findOpenEvolutionCaseByFrictionSignature(agentRoot, "missing")).toBeNull()
  })

  it("appends evidence and trace events without copying private payloads into required fields", () => {
    const agentRoot = makeAgentRoot()
    const created = createEvolutionCase(agentRoot, baseCaseInput())

    const updated = addEvolutionEvidence(agentRoot, created.id, {
      kind: "session_event",
      locator: "state/sessions/ari/mcp/codex.json#event-1",
      capturedAt: "2026-05-23T20:10:00.000Z",
      redaction: "private_ref",
      reason: "Pointer to the session event; content intentionally not copied",
    })
    appendEvolutionTraceEvent(agentRoot, created.id, {
      type: "evidence_added",
      reason: "Added private session evidence pointer",
      evidenceRefs: [updated.evidenceRefs[1]!.locator],
    })

    expect(updated.evidenceRefs).toHaveLength(2)
    expect(updated.evidenceRefs[1]).not.toHaveProperty("payload")
    expect(readEvolutionTrace(agentRoot, created.id).map((event) => event.type)).toEqual(["noticed", "evidence_added", "evidence_added"])
  })

  it("records decisions, verification, delivery, and ratification as distinct state", () => {
    const agentRoot = makeAgentRoot()
    const created = createEvolutionCase(agentRoot, baseCaseInput())

    recordEvolutionDecision(agentRoot, created.id, {
      decision: "delegate",
      reason: "Low-risk tooling repair",
    })
    recordEvolutionVerification(agentRoot, created.id, {
      status: "partial",
      checkedAt: "2026-05-23T20:15:00.000Z",
      objective: "Semantic search works or degraded mode is documented",
      commands: ["desk_search semantic query"],
      evidenceRefs: ["mcp://desk/desk_search"],
      residualRisk: "Ollama may still be stopped on another machine",
      missingChecks: ["fresh machine smoke"],
    })
    recordEvolutionVerification(agentRoot, created.id, {
      status: "passed",
      checkedAt: "2026-05-23T20:16:00.000Z",
      objective: "Semantic search works or degraded mode is documented",
      commands: ["desk_search semantic query"],
      evidenceRefs: ["mcp://desk/desk_search#passed"],
      residualRisk: null,
      missingChecks: [],
    })
    recordEvolutionDelivery(agentRoot, created.id, {
      pullRequest: { url: "https://github.com/ourostack/ouroboros-skills/pull/61", openedAt: "2026-05-23T20:20:00.000Z" },
      merged: null,
      released: null,
      installedLocal: null,
    })
    const ratified = recordEvolutionRatification(agentRoot, created.id, {
      destination: "desk_lesson",
      locator: "/Users/owner/desk/_meta/tips/desk-semantic-search.md",
      landedAt: "2026-05-23T20:25:00.000Z",
      reason: "Future agents need repair guidance",
    })

    expect(ratified.decision?.decision).toBe("delegate")
    expect(ratified.verification?.status).toBe("passed")
    expect(ratified.delivery.pullRequest?.url).toContain("pull/61")
    expect(ratified.delivery.merged).toBeNull()
    expect(ratified.ratification?.destination).toBe("desk_lesson")
  })

  it("records every delegation with no cap and refuses missing or finished cases", () => {
    const agentRoot = makeAgentRoot()
    const created = createEvolutionCase(agentRoot, baseCaseInput())

    expect(checkEvolutionCaseOpen(agentRoot, created.id)).toMatchObject({ open: true, code: "open" })
    expect(checkEvolutionCaseOpen(agentRoot, "missing")).toMatchObject({ open: false, code: "case_not_found" })
    recordEvolutionDelegation(agentRoot, created.id, { target: "coding-001", reason: "first coding session" })
    const twice = recordEvolutionDelegation(agentRoot, created.id, { target: "coding-002", reason: "second coding session" })
    expect(twice.delegationRefs).toEqual(["coding-001", "coding-002"])
    expect(readEvolutionTrace(agentRoot, created.id).filter((event) => event.type === "delegated").map((event) => event.target))
      .toEqual(["coding-001", "coding-002"])

    deferEvolutionCase(agentRoot, created.id, { reason: "Waiting for desk plugin repair" })
    expect(checkEvolutionCaseOpen(agentRoot, created.id)).toMatchObject({ open: false, code: "terminal_case" })
    expect(() => recordEvolutionDelegation(agentRoot, created.id, { target: "coding-003", reason: "too late" })).toThrow(/deferred/)
    expect(() => recordEvolutionDelegation(agentRoot, "missing", { target: "coding-004", reason: "no case" })).toThrow(/not found/)
  })

  it("reads cases written with the old authority and budget fields and budgeted status", () => {
    const agentRoot = makeAgentRoot()
    const created = createEvolutionCase(agentRoot, baseCaseInput())
    fs.writeFileSync(casePath(agentRoot, created.id), JSON.stringify({
      ...created,
      status: "budgeted",
      authority: { actions: { merge_pr: "reviewer_required" }, updatedAt: created.createdAt, reason: "old gate" },
      budget: { profile: "capture", limits: { codingSessions: 0 }, spent: { codingSessions: 0 }, updatedAt: created.createdAt, reason: "old budget" },
    }), "utf-8")

    expect(summarizeOpenEvolutionCases(agentRoot)).toEqual([{
      id: created.id,
      title: "Desk semantic fallback",
      status: "budgeted",
      nextAction: "decide whether to delegate or ask",
    }])
    expect(recordEvolutionDelegation(agentRoot, created.id, { target: "coding-001", reason: "old gates are ignored" }).delegationRefs).toEqual(["coding-001"])
  })

  it("returns null or empty arrays for unreadable case and trace records", () => {
    const agentRoot = makeAgentRoot()
    const created = createEvolutionCase(agentRoot, baseCaseInput())

    fs.writeFileSync(casePath(agentRoot, "bad-json"), "{bad", "utf-8")
    fs.writeFileSync(casePath(agentRoot, "bad-shape"), JSON.stringify({ id: "bad-shape" }), "utf-8")
    fs.appendFileSync(tracePath(agentRoot, created.id), [
      "{bad",
      JSON.stringify({ caseId: "someone-else", type: "noticed" }),
      JSON.stringify({ caseId: created.id, reason: "missing type" }),
      JSON.stringify({ caseId: created.id, type: "scoped", reason: "usable event" }),
    ].join("\n"), "utf-8")

    expect(readEvolutionCase(agentRoot, "missing")).toBeNull()
    expect(readEvolutionCase(agentRoot, "bad-json")).toBeNull()
    expect(readEvolutionCase(agentRoot, "bad-shape")).toBeNull()
    expect(readEvolutionTrace(agentRoot, "missing")).toEqual([])
    expect(readEvolutionTrace(agentRoot, created.id).map((event) => event.type)).toEqual(["noticed", "scoped"])
  })

  it("requires ratification before terminal closure", () => {
    const agentRoot = makeAgentRoot()
    const created = createEvolutionCase(agentRoot, baseCaseInput())

    expect(() => recordEvolutionDecision(agentRoot, "missing", { decision: "act", reason: "no such case" })).toThrow(/not found/i)
    expect(() => closeEvolutionCase(agentRoot, created.id, { reason: "too early" })).toThrow(/ratification/i)

    const ratified = recordEvolutionRatification(agentRoot, created.id, {
      destination: "none_needed",
      locator: "case://none",
      landedAt: "2026-05-23T20:50:00.000Z",
      reason: "Synthetic case has no durable lesson",
    })
    const closed = closeEvolutionCase(agentRoot, ratified.id, { reason: "Ratified as none needed" })
    const stillClosed = recordEvolutionRatification(agentRoot, closed.id, {
      destination: "desk_lesson",
      locator: "/Users/owner/desk/_meta/tips/synthetic.md",
      landedAt: "2026-05-23T20:55:00.000Z",
      reason: "Late ratification update preserves closure",
    })

    expect(closed.status).toBe("closed")
    expect(stillClosed.status).toBe("closed")
  })

  it("summarizes every non-initial status with a concrete next action", () => {
    const agentRoot = makeAgentRoot()
    const created = createEvolutionCase(agentRoot, baseCaseInput())
    const expectedNextActionByStatus = new Map([
      ["noticed", "scope the case"],
      ["capturing", "scope the case"],
      ["scoped", "decide whether to delegate or ask"],
      ["delegating", "monitor delegated coding work"],
      ["verifying", "verify against the original objective"],
      ["waiting_for_merge", "check PR state and merge when green"],
      ["updating_runtime", "verify release or local install state"],
      ["ratifying", "land or record ratification"],
      ["evaluating", "record recurrence or improvement evidence"],
      ["closed", "no action"],
      ["blocked", "resolve the blocker"],
      ["deferred", "resume only when the deferral condition changes"],
    ] as const)

    for (const [status, nextAction] of expectedNextActionByStatus) {
      expect(nextEvolutionActionForStatus(status)).toBe(nextAction)

      const record = readEvolutionCase(agentRoot, created.id)
      if (!record) throw new Error("expected evolution case fixture to exist")
      fs.writeFileSync(casePath(agentRoot, created.id), JSON.stringify({
        ...record,
        status,
        closedAt: status === "closed" || status === "blocked" || status === "deferred" ? "2026-05-23T21:00:00.000Z" : null,
      }, null, 2), "utf-8")

      expect(summarizeOpenEvolutionCases(agentRoot)).toEqual(status === "closed" || status === "blocked" || status === "deferred"
        ? []
        : [{
          id: created.id,
          title: "Desk semantic fallback",
          status,
          nextAction,
        }])
      if (status === "closed" || status === "blocked" || status === "deferred") {
        expect(listEvolutionCases(agentRoot).map((item) => ({ status: item.status, nextAction: summarizeOpenEvolutionCases(agentRoot)[0]?.nextAction }))[0]?.status).toBe(status)
      }
    }
  })
})
