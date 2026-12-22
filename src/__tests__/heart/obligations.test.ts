import { describe, it, expect, beforeEach, afterEach } from "vitest"
import * as fs from "fs"
import * as path from "path"
import * as os from "os"
import {
  createObligation,
  readObligations,
  readPendingObligations,
  readVerifiedObligations,
  readVerifiedPendingObligations,
  fulfillObligation,
  findPendingObligationForOrigin,
  advanceObligation,
  markObligationReturnReady,
  isActiveReturnObligationRecord,
} from "../../arc/obligations"
import { expectCappedAgentContent, makeOversizedAgentContent } from "../helpers/content-cap"

describe("obligations store", () => {
  let tmpDir: string

  beforeEach(() => {
    tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "obligations-test-"))
  })

  afterEach(() => {
    fs.rmSync(tmpDir, { recursive: true, force: true })
  })

  const sampleOrigin = { friendId: "friend-1", channel: "cli", key: "session" }

  describe("createObligation", () => {
    it("keeps machine provenance separate from the person owed a return", () => {
      const obligation = createObligation(tmpDir, {
        origin: { friendId: "ouro-external-event", channel: "external-event", key: "guard:usenet" },
        sourceProvenance: { kind: "machine_evidence", source: "guard", ref: "usenet" },
        owedTo: sampleOrigin,
        requestId: "request-top-up",
        content: "check the download path after Ari tops up credit",
      })

      expect(obligation.sourceProvenance).toEqual({ kind: "machine_evidence", source: "guard", ref: "usenet" })
      expect(obligation.owedTo).toEqual(sampleOrigin)
      expect(obligation.requestId).toBe("request-top-up")
    })

    it("does not create an obligation from machine evidence alone", () => {
      expect(() => createObligation(tmpDir, {
        origin: { friendId: "ouro-external-event", channel: "external-event", key: "guard:usenet" },
        sourceProvenance: { kind: "machine_evidence", source: "guard", ref: "usenet" },
        content: "raw machine evidence",
      })).toThrow(/owed/i)
      expect(readObligations(tmpDir)).toEqual([])
    })

    it("writes a JSON file under arc/obligations/", () => {
      const obligation = createObligation(tmpDir, {
        origin: sampleOrigin,
        content: "think about their architecture question",
      })

      expect(obligation.id).toBeTruthy()
      expect(obligation.status).toBe("pending")
      expect(obligation.createdAt).toBeTruthy()
      expect(obligation.origin).toEqual(sampleOrigin)
      expect(obligation.content).toBe("think about their architecture question")

      const filePath = path.join(tmpDir, "arc", "obligations", `${obligation.id}.json`)
      expect(fs.existsSync(filePath)).toBe(true)

      const stored = JSON.parse(fs.readFileSync(filePath, "utf-8"))
      expect(stored.id).toBe(obligation.id)
      expect(stored.status).toBe("pending")
    })

    it("caps oversized agent-authored obligation content before writing JSON", () => {
      const oversized = makeOversizedAgentContent("obligation ")
      const obligation = createObligation(tmpDir, {
        origin: sampleOrigin,
        content: oversized,
      })

      const filePath = path.join(tmpDir, "arc", "obligations", `${obligation.id}.json`)
      const stored = JSON.parse(fs.readFileSync(filePath, "utf-8"))
      expectCappedAgentContent(stored.content, oversized)
    })

    it("includes bridgeId when provided", () => {
      const obligation = createObligation(tmpDir, {
        origin: sampleOrigin,
        bridgeId: "bridge-42",
        content: "relay info across sessions",
      })

      expect(obligation.bridgeId).toBe("bridge-42")
    })

    it("generates unique IDs for multiple obligations", () => {
      const ob1 = createObligation(tmpDir, { origin: sampleOrigin, content: "first" })
      const ob2 = createObligation(tmpDir, { origin: sampleOrigin, content: "second" })
      expect(ob1.id).not.toBe(ob2.id)
    })
  })

  describe("readObligations", () => {
    it("returns empty array when directory does not exist", () => {
      expect(readObligations(tmpDir)).toEqual([])
    })

    it("returns all obligations", () => {
      createObligation(tmpDir, { origin: sampleOrigin, content: "first" })
      createObligation(tmpDir, { origin: sampleOrigin, content: "second" })

      const all = readObligations(tmpDir)
      expect(all).toHaveLength(2)
    })

    it("skips malformed JSON files", () => {
      createObligation(tmpDir, { origin: sampleOrigin, content: "valid" })

      const obligationsDir = path.join(tmpDir, "arc", "obligations")
      fs.writeFileSync(path.join(obligationsDir, "bad.json"), "not json", "utf-8")

      const all = readObligations(tmpDir)
      expect(all).toHaveLength(1)
      expect(all[0].content).toBe("valid")
    })

    it("skips parseable JSON files that are not readable obligations", () => {
      createObligation(tmpDir, { origin: sampleOrigin, content: "valid" })

      const obligationsDir = path.join(tmpDir, "arc", "obligations")
      const invalidShapes = [
        null,
        [],
        { content: "missing id", status: "pending" },
        { id: "bad-content", status: "pending" },
      ]
      invalidShapes.forEach((shape, index) => {
        fs.writeFileSync(path.join(obligationsDir, `invalid-${index}.json`), `${JSON.stringify(shape)}\n`, "utf-8")
      })

      const all = readObligations(tmpDir)
      expect(all).toHaveLength(1)
      expect(all[0].content).toBe("valid")
      expect(readVerifiedObligations(tmpDir).map((obligation) => obligation.content)).toEqual(["valid"])
    })

    it("keeps legacy-readable obligations visible while exposing only verified obligations for recovery", () => {
      const obligationsDir = path.join(tmpDir, "arc", "obligations")
      fs.mkdirSync(obligationsDir, { recursive: true })
      const validStatuses = ["pending", "investigating", "waiting_for_merge", "updating_runtime", "fulfilled"]
      validStatuses.forEach((status) => {
        fs.writeFileSync(path.join(obligationsDir, `valid-${status}.json`), `${JSON.stringify({
          id: `valid-${status}`,
          content: `valid ${status}`,
          status,
          createdAt: "2026-06-08T12:00:00.000Z",
          origin: sampleOrigin,
        })}\n`, "utf-8")
      })
      fs.writeFileSync(path.join(obligationsDir, "legacy-missing-origin.json"), `${JSON.stringify({
        id: "legacy-missing-origin",
        content: "visible legacy obligation",
        status: "pending",
        createdAt: "2026-06-08T12:00:00.000Z",
      })}\n`, "utf-8")
      fs.writeFileSync(path.join(obligationsDir, "legacy-missing-status.json"), `${JSON.stringify({
        id: "legacy-missing-status",
        content: "visible missing status",
        createdAt: "2026-06-08T12:00:00.000Z",
        origin: sampleOrigin,
      })}\n`, "utf-8")
      fs.writeFileSync(path.join(obligationsDir, "legacy-non-string-status.json"), `${JSON.stringify({
        id: "legacy-non-string-status",
        content: "visible non-string status",
        status: 1,
        createdAt: "2026-06-08T12:00:00.000Z",
        origin: sampleOrigin,
      })}\n`, "utf-8")
      fs.writeFileSync(path.join(obligationsDir, "legacy-unknown-status.json"), `${JSON.stringify({
        id: "legacy-unknown-status",
        content: "visible unknown status",
        status: "returning",
        createdAt: "2026-06-08T12:00:00.000Z",
        origin: sampleOrigin,
      })}\n`, "utf-8")
      fs.writeFileSync(path.join(obligationsDir, "legacy-missing-created.json"), `${JSON.stringify({
        id: "legacy-missing-created",
        content: "visible missing createdAt",
        status: "pending",
        origin: sampleOrigin,
      })}\n`, "utf-8")

      const readable = readObligations(tmpDir).map((obligation) => obligation.id)
      const verified = readVerifiedObligations(tmpDir).map((obligation) => obligation.id)
      const verifiedPending = readVerifiedPendingObligations(tmpDir).map((obligation) => obligation.id)

      expect(readable).toEqual([
        "legacy-missing-created",
        "legacy-missing-origin",
        "legacy-missing-status",
        "legacy-non-string-status",
        "legacy-unknown-status",
        "valid-fulfilled",
        "valid-investigating",
        "valid-pending",
        "valid-updating_runtime",
        "valid-waiting_for_merge",
      ])
      expect(verified).toEqual([
        "valid-fulfilled",
        "valid-investigating",
        "valid-pending",
        "valid-updating_runtime",
        "valid-waiting_for_merge",
      ])
      expect(verifiedPending).toEqual([
        "valid-investigating",
        "valid-pending",
        "valid-updating_runtime",
        "valid-waiting_for_merge",
      ])
    })

    it("skips non-json files", () => {
      createObligation(tmpDir, { origin: sampleOrigin, content: "valid" })

      const obligationsDir = path.join(tmpDir, "arc", "obligations")
      fs.writeFileSync(path.join(obligationsDir, "readme.txt"), "ignore me", "utf-8")

      const all = readObligations(tmpDir)
      expect(all).toHaveLength(1)
    })
  })

  describe("readPendingObligations", () => {
    it("returns only pending obligations", () => {
      const ob1 = createObligation(tmpDir, { origin: sampleOrigin, content: "pending one" })
      createObligation(tmpDir, { origin: sampleOrigin, content: "pending two" })
      fulfillObligation(tmpDir, ob1.id)

      const pending = readPendingObligations(tmpDir)
      expect(pending).toHaveLength(1)
      expect(pending[0].content).toBe("pending two")
    })

    it("reads a promise the v2 daemon closed with its outcome as closed", () => {
      for (const outcome of ["kept", "not_kept", "moot", "unknown"]) {
        const ob = createObligation(tmpDir, { origin: sampleOrigin, content: outcome })
        advanceObligation(tmpDir, ob.id, { status: outcome as "fulfilled" })
      }
      expect(readPendingObligations(tmpDir)).toEqual([])
    })

    it("keeps investigating obligations in the active set", () => {
      const ob = createObligation(tmpDir, { origin: sampleOrigin, content: "debug the loop" })
      advanceObligation(tmpDir, ob.id, {
        status: "investigating",
        currentSurface: { kind: "coding", label: "codex coding-001" },
      })

      const pending = readPendingObligations(tmpDir)
      expect(pending).toHaveLength(1)
      expect(pending[0].status).toBe("investigating")
      expect(pending[0].currentSurface).toEqual({ kind: "coding", label: "codex coding-001" })
    })

    it("caps oversized agent-authored obligation progress fields before writing JSON", () => {
      const oversized = makeOversizedAgentContent("obligation progress ")
      const obligation = createObligation(tmpDir, { origin: sampleOrigin, content: "short" })

      advanceObligation(tmpDir, obligation.id, {
        status: "investigating",
        currentArtifact: oversized,
        nextAction: oversized,
        latestNote: oversized,
      })

      const filePath = path.join(tmpDir, "arc", "obligations", `${obligation.id}.json`)
      const stored = JSON.parse(fs.readFileSync(filePath, "utf-8"))
      expectCappedAgentContent(stored.currentArtifact, oversized)
      expectCappedAgentContent(stored.nextAction, oversized)
      expectCappedAgentContent(stored.latestNote, oversized)
    })

    it("returns empty array when all are fulfilled", () => {
      const ob = createObligation(tmpDir, { origin: sampleOrigin, content: "done" })
      fulfillObligation(tmpDir, ob.id)

      expect(readPendingObligations(tmpDir)).toEqual([])
    })
  })

  describe("fulfillObligation", () => {
    it("updates status to fulfilled and sets fulfilledAt", () => {
      const ob = createObligation(tmpDir, { origin: sampleOrigin, content: "to fulfill" })
      fulfillObligation(tmpDir, ob.id)

      const all = readObligations(tmpDir)
      expect(all).toHaveLength(1)
      expect(all[0].status).toBe("fulfilled")
      expect(all[0].fulfilledAt).toBeTruthy()
    })

    it("is a no-op for non-existent obligation ID", () => {
      createObligation(tmpDir, { origin: sampleOrigin, content: "exists" })

      // Should not throw
      fulfillObligation(tmpDir, "nonexistent-id")

      const all = readObligations(tmpDir)
      expect(all).toHaveLength(1)
      expect(all[0].status).toBe("pending")
    })
  })

  describe("markObligationReturnReady", () => {
    it("requires one open obligation and records exact return evidence", () => {
      expect(() => markObligationReturnReady(tmpDir, "missing", "effect:1")).toThrow("Open obligation not found")

      const closed = createObligation(tmpDir, { origin: sampleOrigin, content: "already returned" })
      fulfillObligation(tmpDir, closed.id)
      expect(() => markObligationReturnReady(tmpDir, closed.id, "effect:1")).toThrow("Open obligation not found")

      const open = createObligation(tmpDir, { origin: sampleOrigin, content: "return this" })
      expect(() => markObligationReturnReady(tmpDir, open.id, "   ")).toThrow("return evidence is required")
      expect(markObligationReturnReady(tmpDir, open.id, "effect:1")).toMatchObject({
        id: open.id,
        returnEvidenceRef: "effect:1",
        returnReadyAt: expect.any(String),
      })

      const machineOnly = createObligation(tmpDir, { origin: sampleOrigin, content: "machine-owned return" })
      const machineOnlyPath = path.join(tmpDir, "arc", "obligations", `${machineOnly.id}.json`)
      const legacyMachineOnly = JSON.parse(fs.readFileSync(machineOnlyPath, "utf8"))
      delete legacyMachineOnly.owedTo
      fs.writeFileSync(machineOnlyPath, JSON.stringify(legacyMachineOnly))
      expect(markObligationReturnReady(tmpDir, machineOnly.id, "effect:machine")).toMatchObject({
        id: machineOnly.id,
        returnEvidenceRef: "effect:machine",
      })
    })
  })

  it("rejects malformed records at the active return-obligation boundary", () => {
    expect(isActiveReturnObligationRecord({ status: "pending" })).toBe(false)
  })

  describe("advanceObligation", () => {
    it("updates lifecycle state, current surface, and updatedAt", () => {
      const ob = createObligation(tmpDir, { origin: sampleOrigin, content: "fix the visible loop" })
      advanceObligation(tmpDir, ob.id, {
        status: "waiting_for_merge",
        currentSurface: { kind: "merge", label: "PR #999" },
        latestNote: "checks green, ready to merge",
      })

      const all = readObligations(tmpDir)
      expect(all).toHaveLength(1)
      expect(all[0].status).toBe("waiting_for_merge")
      expect(all[0].currentSurface).toEqual({ kind: "merge", label: "PR #999" })
      expect(all[0].latestNote).toBe("checks green, ready to merge")
      expect(all[0].updatedAt).toBeTruthy()
    })

    it("can update note without changing status or surface", () => {
      const ob = createObligation(tmpDir, { origin: sampleOrigin, content: "keep Ari posted" })
      advanceObligation(tmpDir, ob.id, {
        latestNote: "still tracing the issue",
      })

      const all = readObligations(tmpDir)
      expect(all[0].status).toBe("pending")
      expect(all[0].currentSurface).toBeUndefined()
      expect(all[0].latestNote).toBe("still tracing the issue")
      expect(all[0].updatedAt).toBeTruthy()
    })

    it("persists current artifact and next action for live status surfacing", () => {
      const ob = createObligation(tmpDir, { origin: sampleOrigin, content: "close the loop visibly" })
      advanceObligation(tmpDir, ob.id, {
        status: "waiting_for_merge",
        currentSurface: { kind: "merge", label: "PR #123" },
        currentArtifact: "PR #123",
        nextAction: "wait for checks, merge PR #123, then update runtime",
        latestNote: "opened PR #123",
      })

      const all = readObligations(tmpDir)
      expect(all[0].currentArtifact).toBe("PR #123")
      expect(all[0].nextAction).toBe("wait for checks, merge PR #123, then update runtime")
      expect(all[0].latestNote).toBe("opened PR #123")
    })
  })

  describe("findPendingObligationForOrigin", () => {
    it("finds a pending obligation matching the origin", () => {
      createObligation(tmpDir, { origin: sampleOrigin, content: "the one" })
      createObligation(tmpDir, {
        origin: { friendId: "other", channel: "teams", key: "session" },
        content: "not this one",
      })

      const found = findPendingObligationForOrigin(tmpDir, sampleOrigin)
      expect(found).toBeDefined()
      expect(found!.content).toBe("the one")
    })

    it("returns undefined when no pending obligation matches", () => {
      createObligation(tmpDir, {
        origin: { friendId: "other", channel: "teams", key: "session" },
        content: "different origin",
      })

      const found = findPendingObligationForOrigin(tmpDir, sampleOrigin)
      expect(found).toBeUndefined()
    })

    it("does not return fulfilled obligations", () => {
      const ob = createObligation(tmpDir, { origin: sampleOrigin, content: "fulfilled" })
      fulfillObligation(tmpDir, ob.id)

      const found = findPendingObligationForOrigin(tmpDir, sampleOrigin)
      expect(found).toBeUndefined()
    })

    it("returns active investigating obligations for the origin", () => {
      const ob = createObligation(tmpDir, { origin: sampleOrigin, content: "follow the coding session" })
      advanceObligation(tmpDir, ob.id, {
        status: "investigating",
        currentSurface: { kind: "coding", label: "codex coding-001" },
      })

      const found = findPendingObligationForOrigin(tmpDir, sampleOrigin)
      expect(found).toBeDefined()
      expect(found!.status).toBe("investigating")
    })
  })
})
