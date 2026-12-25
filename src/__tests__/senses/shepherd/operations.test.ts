import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { assert, beforeEach, describe, expect, it, vi } from "vitest"
import * as sqlite from "../../../heart/sqlite"
import { runShepherdOperation, type ShepherdOperationDeps } from "../../../senses/shepherd/operations"
import { readGuidance } from "../../../senses/shepherd/guidance"
import { checkInStorePath, openCheckInStore, type CheckInStore, type DispatchInput } from "../../../senses/shepherd/checkin-store"
import { feedbackStorePath, openFeedbackStore, readFeedbackSnapshot } from "../../../senses/shepherd/feedback-store"
import { readCheckInSnapshot } from "../../../senses/shepherd/recovery"
import { readShepherdMandates } from "../../../heart/shepherd/mandates"
import { buildShepherdSupervisionView, type ShepherdSupervisionSnapshot } from "../../../heart/shepherd/supervision"

vi.mock("node:fs", async importOriginal => {
  const actual = await importOriginal<typeof import("node:fs")>()
  return { ...actual, renameSync: vi.fn(actual.renameSync), writeFileSync: vi.fn(actual.writeFileSync), unlinkSync: vi.fn(actual.unlinkSync) }
})

let root: string
let deps: ShepherdOperationDeps
let sessions: Array<{ id: string; cwd: string; instance: string }>
const admin = { agent: "ouro", expectedRevision: 0, requestId: "request-1" }

function claimIn(store: CheckInStore, overrides: Partial<DispatchInput> = {}, state: "unknown" | "not_sent" = "unknown") {
  const result = store.claimDispatch({
    host: "cmux", session: "terminal-1", instance: "pid:7:start:42", screenFingerprint: "screen",
    guidanceRevision: "0", reply: "Continue.", trigger: "immediate", transition: "stop", at: new Date().toISOString(), ...overrides,
  }, "test-worker")!
  store.completeDispatch(result.id, "test-worker", { state, reason: state === "unknown" ? "timeout" : "refused" })
  return result.id
}

function claim(overrides?: Partial<DispatchInput>, state?: "unknown" | "not_sent") {
  const store = openCheckInStore(checkInStorePath(root))
  try { return claimIn(store, overrides, state) } finally { store.close() }
}

function seedRetirementEvidence() {
  // Keep the real claim/completion checks but commit the fixture once, not once per write.
  using open = vi.spyOn(sqlite, "openDatabase")
  const store = openCheckInStore(checkInStorePath(root))
  try {
    const connection = open.mock.results[0]
    assert(connection?.type === "return")
    connection.value.transaction(() => {
      claimIn(store, { host: "herdr", session: "foreign" })
      claimIn(store)
      for (let index = 0; index < 201; index++) claimIn(store, { session: `retired-${index}` })
    })()
  } finally { store.close() }
}

beforeEach(async () => {
  const actual = await vi.importActual<typeof import("node:fs")>("node:fs")
  vi.mocked(fs.renameSync).mockReset().mockImplementation(actual.renameSync)
  vi.mocked(fs.writeFileSync).mockReset().mockImplementation(actual.writeFileSync)
  vi.mocked(fs.unlinkSync).mockReset().mockImplementation(actual.unlinkSync)
  root = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), "shepherd-operations-")))
  sessions = [{ id: "terminal-1", cwd: root, instance: "pid:7:start:42" }]
  deps = {
    agentRoot: () => root,
    resolveOwner: async () => ({ actorId: "existing-local-owner" }),
    host: async () => ({ name: "cmux", list: async () => sessions, retirementInventory: async () => sessions.map(session => session.id) }),
    senseStopped: async () => ({ kind: "daemon_lifecycle", checkedAt: new Date().toISOString(), enabled: false, processState: "stopped" }),
  }
})

describe("trusted local-owner operation composition", () => {
  it("inspects without host access and grants fully scoped mandates with unprefixed revocation", async () => {
    const id = claim()
    expect(await runShepherdOperation({ kind: "shepherd.inspect", agent: "ouro", limit: 1, id }, deps))
      .toMatchObject({ entries: [expect.objectContaining({ id })] })
    await runShepherdOperation({
      kind: "shepherd.mandate.grant", ...admin, project: root, task: "Finish tests",
      expiresAt: new Date(Date.now() + 60_000).toISOString(), host: "cmux", session: "terminal-1", instance: "pid:7:start:42",
    }, deps)
    const mandate = readShepherdMandates(root).mandates[0]!
    expect(mandate.target).toMatchObject({ host: "cmux", session: "terminal-1", instance: "pid:7:start:42" })
    await runShepherdOperation({
      kind: "shepherd.mandate.revoke", ...admin, expectedRevision: 1, requestId: "revoke", id: mandate.id.slice("mandate:".length),
    }, deps)
    expect(readShepherdMandates(root).mandates[0]!.status).toBe("revoked")
  })

  it("rejects missing or ambiguous live terminals and handles a verified terminal without cwd", async () => {
    const command = { kind: "shepherd.pause" as const, ...admin, host: "cmux" as const, session: "terminal-1" }
    sessions = []
    await expect(runShepherdOperation(command, deps)).rejects.toThrow(/unique verified/)
    sessions = Array.from({ length: 2 }, () => ({ id: "terminal-1", cwd: root, instance: "process" }))
    await expect(runShepherdOperation(command, deps)).rejects.toThrow(/unique verified/)
    deps.host = async () => ({ name: "cmux", list: async () => [{ id: "terminal-1" }] })
    await runShepherdOperation(command, deps)
    expect(readGuidance(root).pauses[0]).toMatchObject({ paused: true, session: "terminal-1" })
  })

  it("refuses nonexistent dispatches, wrong custody hosts and unsupported operations", async () => {
    const command = { kind: "shepherd.reconcile" as const, ...admin, id: "a".repeat(64), resolution: "retired" as const }
    await expect(runShepherdOperation(command, deps)).rejects.toThrow(/dispatch not found/)
    const id = claim()
    deps.host = async () => ({ name: "herdr", list: async () => [] })
    await expect(runShepherdOperation({ ...command, id }, deps)).rejects.toThrow(/custody host/)
    await expect(Reflect.apply(runShepherdOperation, undefined, [{ ...admin, kind: "unsupported" }, deps]))
      .rejects.toThrow(/unsupported/)
  })

  it("refuses missing custody, incomplete retirement inventories and relative archive paths", async () => {
    const command = { kind: "shepherd.maintenance" as const, ...admin, destination: path.join(root, "archive") }
    await expect(runShepherdOperation(command, deps)).rejects.toThrow(/store is missing/)
    deps.host = async () => ({ name: "cmux", list: async () => [] })
    await expect(runShepherdOperation(command, deps)).rejects.toThrow(/inventory/)
    claim()
    deps.host = async () => ({ name: "cmux", list: async () => [], retirementInventory: async () => [] })
    await expect(runShepherdOperation({ ...command, destination: "relative" }, deps)).rejects.toThrow(/absolute/)
    expect(fs.existsSync(command.destination)).toBe(false)
  })

  it("deduplicates repeated retired process instances before archiving", async () => {
    claim({}, "not_sent")
    claim({ transition: "second-stop", screenFingerprint: "second-screen" }, "not_sent")
    sessions = []
    expect(await runShepherdOperation({
      kind: "shepherd.maintenance", ...admin,
      expectedRevision: readCheckInSnapshot(checkInStorePath(root), { limit: 1 }).revision!, destination: path.join(root, "archive"),
    }, deps)).toMatchObject({ archivedCount: 2 })
  })

  it("bounds retirement evidence across pages without retiring present or foreign-host terminals", async () => {
    seedRetirementEvidence()
    await expect(runShepherdOperation({
      kind: "shepherd.maintenance", ...admin, destination: path.join(root, "archive"),
    }, deps)).rejects.toThrow(/exceeds 200 retired instances/)
    expect(fs.existsSync(path.join(root, "archive"))).toBe(false)

    // At exactly 200 missing instances, counting either protected terminal would still trip the cap.
    sessions.push({ ...sessions[0]!, id: "retired-200" })
    await expect(runShepherdOperation({
      kind: "shepherd.maintenance", ...admin, destination: "relative",
    }, deps)).rejects.toThrow(/destination must be absolute/)
  })

  it.each(["copying", "prepared", "swapped"])("resumes the actual maintenance operation after a %s interruption", async stage => {
    const id = claim()
    sessions = []
    await runShepherdOperation({
      kind: "shepherd.reconcile", ...admin, id, resolution: "retired",
      expectedRevision: readCheckInSnapshot(checkInStorePath(root), { limit: 1 }).revision!,
    }, deps)
    const command = {
      kind: "shepherd.maintenance" as const, ...admin, requestId: "archive",
      expectedRevision: readCheckInSnapshot(checkInStorePath(root), { limit: 1 }).revision!, destination: path.join(root, "archives"),
    }
    const actual = await vi.importActual<typeof import("node:fs")>("node:fs")
    const file = checkInStorePath(root)
    if (stage === "copying") {
      vi.mocked(fs.writeFileSync).mockImplementation((candidate, data, options) => {
        if (String(candidate).includes("/archives/custody-") && data === "") throw new Error("interrupted fixture")
        return actual.writeFileSync(candidate, data, options)
      })
    } else if (stage === "prepared") {
      vi.mocked(fs.renameSync).mockImplementation((from, to) => {
        if (String(from).includes(".replacement-") && String(to) === file) throw new Error("interrupted fixture")
        return actual.renameSync(from, to)
      })
    } else {
      vi.mocked(fs.unlinkSync).mockImplementation(candidate => {
        if (String(candidate) === `${file}.maintenance.json`) throw new Error("interrupted fixture")
        return actual.unlinkSync(candidate)
      })
    }
    await expect(runShepherdOperation(command, deps)).rejects.toThrow("interrupted fixture")
    vi.mocked(fs.writeFileSync).mockImplementation(actual.writeFileSync)
    vi.mocked(fs.renameSync).mockImplementation(actual.renameSync)
    vi.mocked(fs.unlinkSync).mockImplementation(actual.unlinkSync)
    expect(() => readCheckInSnapshot(file, { limit: 1 })).toThrow(/maintenance/)
    expect(await runShepherdOperation(command, deps)).toMatchObject({ archivedCount: 1, retainedCount: 0 })
    expect(fs.existsSync(`${file}.maintenance.json`)).toBe(false)
  })

  it("reports unavailable observation and missing custody honestly without contacting the host", async () => {
    deps.host = vi.fn()
    const result = await runShepherdOperation({ kind: "shepherd.status", agent: "ouro" }, deps)
    expect(result).toMatchObject({
      supervision: { freshness: { status: "unknown" } }, custody: { state: "missing", totalCount: null },
      automation: { mode: "legacy_unqualified", mandatesEnforcedForAllTriggers: false, unattendedKeysPossible: false },
    })
    expect(deps.host).not.toHaveBeenCalled()
    expect(fs.existsSync(path.join(root, "state"))).toBe(false)
  })

  it("returns the supervision view built from a valid observation, exactly as the Shepherd projection builds it", async () => {
    const now = Date.parse("2026-11-23T12:00:00.000Z")
    const observation: ShepherdSupervisionSnapshot = {
      schemaVersion: 1, agentName: "ouro", observedAt: new Date(now - 5_000).toISOString(),
      sourceHealth: { host: "ok", guidance: "ok", mandates: "ok", returns: "ok", custody: "ok", notices: "ok" },
      sessions: { totalCount: 1, truncated: false, items: [{
        host: "cmux", session: "pane:1", instance: "process:123:456", label: "test terminal",
        harness: "copilot", project: "/project", activity: "idle", observedAt: new Date(now - 5_000).toISOString(),
        lastDecision: "done", lastAction: "let_through", lastReason: "Reported finished", lastActionAt: new Date(now - 5_000).toISOString(),
        withheldReason: "No current mandate", authority: "absent", capability: "unsupported",
      }] },
      timeline: { totalCount: 1, truncated: false, items: [{ id: "return:1", host: "cmux", session: "pane:1",
        instance: "process:123:456", at: new Date(now - 5_000).toISOString(), kind: "judgment", summary: "done" }] },
      custody: { revision: 0, bytes: 4096, capacity: "normal", claims: { totalCount: 0, truncated: false, items: [] } },
      sourceErrors: [],
    }
    const dir = path.join(root, "state", "senses", "shepherd")
    fs.mkdirSync(dir, { recursive: true, mode: 0o700 })
    fs.writeFileSync(path.join(dir, "supervision-observation.json"), JSON.stringify(observation), { mode: 0o600 })
    vi.useFakeTimers({ toFake: ["Date"] })
    vi.setSystemTime(now)
    try {
      const result = await runShepherdOperation({ kind: "shepherd.status", agent: "ouro" }, deps) as { supervision: unknown }
      expect(result.supervision).toEqual(buildShepherdSupervisionView(observation, now))
      expect(result.supervision).toMatchObject({ freshness: { status: "fresh" }, sessions: { totalCount: 1 } })
    } finally { vi.useRealTimers() }
  })

  it("grants and revokes exact mandates with resolved local-owner provenance and request retries", async () => {
    const command = {
      kind: "shepherd.mandate.grant" as const, ...admin, project: root, task: "Finish the approved tests.",
      expiresAt: new Date(Date.now() + 60_000).toISOString(),
    }
    const receipt = await runShepherdOperation(command, deps)
    expect(await runShepherdOperation(command, deps)).toEqual(receipt)
    const state = readShepherdMandates(root)
    expect(state.mandates[0]).toMatchObject({ target: { project: root }, provenance: { actorId: "existing-local-owner" } })
    await runShepherdOperation({ kind: "shepherd.mandate.revoke", ...admin, expectedRevision: 1, requestId: "revoke", id: state.mandates[0]!.id }, deps)
    expect(readShepherdMandates(root).mandates[0]!.status).toBe("revoked")
  })

  it("authenticates before creating state or resolving a host", async () => {
    deps.resolveOwner = async () => { throw new Error("existing local owner required") }
    deps.host = vi.fn()
    await expect(runShepherdOperation({ kind: "shepherd.pause", ...admin, host: "cmux", session: "terminal-1" }, deps))
      .rejects.toThrow("existing local owner required")
    expect(deps.host).not.toHaveBeenCalled()
    expect(fs.existsSync(path.join(root, "state"))).toBe(false)
  })

  it("pauses only a verified host identity and preserves idempotence when its cwd changes", async () => {
    const command = { kind: "shepherd.pause" as const, ...admin, host: "cmux" as const, session: "terminal-1" }
    const first = await runShepherdOperation(command, deps)
    expect(readGuidance(root).pauses[0]).toMatchObject({ host: "cmux", session: "terminal-1", paused: true })
    sessions[0]!.cwd = "/changed"
    expect(await runShepherdOperation(command, deps)).toEqual(first)
    await expect(runShepherdOperation({ ...command, requestId: "different-request" }, deps)).rejects.toThrow(/revision/i)
    await expect(runShepherdOperation({ ...command, host: "herdr", expectedRevision: 1, requestId: "wrong-host" }, deps)).rejects.toThrow(/host/i)
  })

  it("resuming does not release unknown custody", async () => {
    const id = claim()
    await runShepherdOperation({ kind: "shepherd.resume", ...admin, host: "cmux", session: "terminal-1" }, deps)
    expect(readCheckInSnapshot(checkInStorePath(root), { limit: 10 }).entries.find(entry => entry.id === id)?.state).toBe("unknown")
  })

  it("never treats a different foreground instance as retirement or caller intent as delivery proof", async () => {
    const id = claim()
    const expectedRevision = readCheckInSnapshot(checkInStorePath(root), { limit: 10 }).revision!
    sessions[0]!.instance = "pid:8:start:99"
    await expect(runShepherdOperation({ kind: "shepherd.reconcile", ...admin, expectedRevision, id, resolution: "retired" }, deps))
      .rejects.toThrow(/retire|still|inventory/i)
    await expect(runShepherdOperation({ kind: "shepherd.reconcile", ...admin, expectedRevision, id, resolution: "delivered" }, deps))
      .rejects.toThrow(/unsupported|receipt/i)
    expect(readCheckInSnapshot(checkInStorePath(root), { limit: 10 }).entries[0]!.reconciliations).toEqual([])
  })

  it("can retire a missing stable terminal, retaining original unknown outcome", async () => {
    const id = claim()
    sessions = []
    const expectedRevision = readCheckInSnapshot(checkInStorePath(root), { limit: 10 }).revision!
    await runShepherdOperation({ kind: "shepherd.reconcile", ...admin, expectedRevision, id, resolution: "retired" }, deps)
    expect(readCheckInSnapshot(checkInStorePath(root), { limit: 10 }).entries[0])
      .toMatchObject({ id, state: "unknown", retired: true })
  })

  it("refuses retirement without a strict host inventory even when ordinary list appears empty", async () => {
    const id = claim()
    deps.host = async () => ({ name: "cmux", list: async () => [] })
    const expectedRevision = readCheckInSnapshot(checkInStorePath(root), { limit: 10 }).revision!
    await expect(runShepherdOperation({ kind: "shepherd.reconcile", ...admin, expectedRevision, id, resolution: "retired" }, deps))
      .rejects.toThrow(/inventory/i)
  })

  it("refuses maintenance when lifecycle proof is unavailable before producing an archive", async () => {
    deps.senseStopped = async () => { throw new Error("daemon lifecycle unavailable") }
    await expect(runShepherdOperation({ kind: "shepherd.maintenance", ...admin, destination: path.join(root, "archive") }, deps))
      .rejects.toThrow("daemon lifecycle unavailable")
    expect(fs.existsSync(path.join(root, "archive"))).toBe(false)
  })

  it("archives only after actual quiescence and strict retirement, and retries the same intent after compaction", async () => {
    const id = claim()
    sessions = []
    await runShepherdOperation({
      kind: "shepherd.reconcile", ...admin, id, resolution: "retired",
      expectedRevision: readCheckInSnapshot(checkInStorePath(root), { limit: 1 }).revision!,
    }, deps)
    const command = {
      kind: "shepherd.maintenance" as const, ...admin, requestId: "archive",
      expectedRevision: readCheckInSnapshot(checkInStorePath(root), { limit: 1 }).revision!, destination: path.join(root, "archives"),
    }
    const receipt = await runShepherdOperation(command, deps)
    expect(receipt).toMatchObject({ archivedCount: 1, retainedCount: 0 })
    expect(await runShepherdOperation(command, deps)).toEqual(receipt)
    expect(readCheckInSnapshot(checkInStorePath(root), { limit: 1 }).totalCount).toBe(0)
  })

  it("inspects and reconciles permanently uncertain feedback records through local-owner operations with stopped-sense proof", async () => {
    const file = feedbackStorePath(root)
    const feedbackId1 = "feedback:11111111-1111-4111-8111-111111111111"
    const feedbackId2 = "feedback:22222222-2222-4222-8222-222222222222"
    const store = openFeedbackStore(file)
    try {
      for (const id of [feedbackId1, feedbackId2]) {
        store.submit({
          id, actorId: "existing-local-owner", agent: "ouro", bodyHash: "a".repeat(64),
          createdAt: "2026-10-15T19:00:00.000Z",
          source: { id: "33333333-3333-4333-8333-333333333333", host: "cmux", label: "Copilot", tty: "/dev/ttys001", cwd: root, task: null },
          packet: { feedback: "Should have caught this.", context: null, screen: "Screen", previousReturn: null },
          recipient: { friendId: "existing-local-owner", aadObjectId: "aad-owner", tenantId: "tenant" },
          receipt: `Orchid: received (${id}).`,
        })
      }
      store.claimReview(feedbackId1, "existing-local-owner", "crashed-worker")
      store.claimReview(feedbackId2, "existing-local-owner", "worker")
      store.completeReview(feedbackId2, "existing-local-owner", "worker", "Recorded.")
      store.claimDelivery(feedbackId2, "existing-local-owner", "sender")
      store.completeDelivery(feedbackId2, "existing-local-owner", "sender", { state: "unknown", reason: "timeout" })
    } finally { store.close() }

    const status = await runShepherdOperation({ kind: "shepherd.status", agent: "ouro" }, deps) as { feedback: { activeCount: number; uncertainCount: number; revision: number } }
    expect(status.feedback).toMatchObject({ state: "ready", activeCount: 2, uncertainCount: 2, revision: 0 })

    const inspected = await runShepherdOperation({ kind: "shepherd.inspect", agent: "ouro", limit: 1, id: feedbackId1 }, deps) as { entries: Array<{ id: string }> }
    expect(inspected.entries.map(entry => entry.id)).toEqual([feedbackId1])

    const page1 = readFeedbackSnapshot(file, { actorId: "existing-local-owner", limit: 1 })
    const page2 = await runShepherdOperation({ kind: "shepherd.inspect", agent: "ouro", limit: 1, cursor: page1.nextCursor! }, deps) as { entries: Array<{ id: string }> }
    expect(page2.entries.map(entry => entry.id)).toEqual([feedbackId2])

    const r1 = await runShepherdOperation({
      kind: "shepherd.reconcile", ...admin, id: feedbackId1,
      resolution: "archived_uncertain_review", reason: "Worker crashed mid-review",
    }, deps)
    expect(r1).toMatchObject({ revision: 1, feedbackId: feedbackId1, resolution: "archived_uncertain_review" })

    const r2 = await runShepherdOperation({
      kind: "shepherd.reconcile", ...admin, expectedRevision: 1, requestId: "request-2", id: feedbackId2,
      resolution: "archived_uncertain_delivery", reason: "Confirmed Teams externally",
    }, deps)
    expect(r2).toMatchObject({ revision: 2, feedbackId: feedbackId2, resolution: "archived_uncertain_delivery" })

    expect(readFeedbackSnapshot(file, { actorId: "existing-local-owner", limit: 10 })).toMatchObject({
      activeCount: 0, uncertainCount: 0, archivedCount: 2, reconciledCount: 2, revision: 2,
    })
  })
})
