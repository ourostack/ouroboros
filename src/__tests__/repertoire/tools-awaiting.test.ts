import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { getChannelCapabilities, type FriendRecord } from "@ouro.bot/friends"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"
import type { ToolContext } from "../../repertoire/tools-base"
import * as awaitFiles from "../../heart/awaiting/await-files"
import { replayIdentitiesPath } from "../../a2a/replay-harness"

vi.mock("fs", async (original) => ({ ...await original<typeof fs>() }))

const mockEmitNervesEvent = vi.fn()
vi.mock("../../nerves/runtime", () => ({
  emitNervesEvent: (...args: any[]) => mockEmitNervesEvent(...args),
}))

const mockGetAgentRoot = vi.fn()
const mockGetAgentName = vi.fn(() => "slugger")
vi.mock("../../heart/identity", () => ({
  getAgentRoot: (...args: any[]) => mockGetAgentRoot(...args),
  getAgentName: (...args: any[]) => mockGetAgentName(...args),
}))

const mockDeliverAwaitAlert = vi.fn()
vi.mock("../../heart/awaiting/await-alert", async (original) => ({
  ...await original<object>(),
  deliverAwaitAlert: (...args: any[]) => mockDeliverAwaitAlert(...args),
}))

import {
  awaitingToolDefinitions,
  cancelStaleAwait,
  cancelRelationshipFollowUps,
  hasActiveExternalEventAwait,
  hasActiveRelationshipFollowUp,
  inspectExternalEventAwait,
  inspectPeerAwait,
  inspectRelationshipFollowUp,
  setAwaitToolDeps,
  resetAwaitToolDeps,
} from "../../repertoire/tools-awaiting"
import { expectedCappedContent, expectedTruncationMarker, expectCappedAgentContent, makeOversizedAgentContent } from "../helpers/content-cap"
import { claimExternalEvent, commitExternalEventDisposition, externalEventAwaitRecordPath, getExternalEventRoot, prepareProductExternalEvents, readExternalEventRecord, recordExternalEvent } from "../../heart/external-events/router"
import { advanceObligation, createObligation, readVerifiedPendingObligations } from "../../arc/obligations"
import { useSampleProduct } from "../test-helpers/sample-product"

const fileAwaitDef = awaitingToolDefinitions.find((d) => d.tool.function.name === "await_condition")!
const resolveAwaitDef = awaitingToolDefinitions.find((d) => d.tool.function.name === "resolve_await")!
const cancelAwaitDef = awaitingToolDefinitions.find((d) => d.tool.function.name === "cancel_await")!
const { readAwaitDefinition } = awaitFiles

function makeTempRoot(): string {
  return fs.mkdtempSync(path.join(os.tmpdir(), "tools-await-"))
}

function parse(result: string): Record<string, unknown> {
  return JSON.parse(result) as Record<string, unknown>
}

function readDoneFile(agentRoot: string, name: string): string {
  return fs.readFileSync(path.join(agentRoot, "awaiting", ".done", `${name}.md`), "utf-8")
}

describe("tools-awaiting", () => {
  useSampleProduct()
  const cleanup: string[] = []
  let agentRoot: string

  beforeEach(() => {
    vi.clearAllMocks()
    agentRoot = makeTempRoot()
    cleanup.push(agentRoot)
    mockGetAgentRoot.mockReturnValue(agentRoot)
    mockGetAgentName.mockReturnValue("slugger")
    resetAwaitToolDeps()
    setAwaitToolDeps({ buildDeliveryDeps: () => ({ agentName: "slugger", queuePending: vi.fn() }) })
    mockDeliverAwaitAlert.mockResolvedValue({ attempted: true, delivery: { status: "delivered_now", detail: "ok" } })
  })

  afterEach(() => {
    resetAwaitToolDeps()
    while (cleanup.length > 0) {
      const entry = cleanup.pop()
      if (entry) fs.rmSync(entry, { recursive: true, force: true })
    }
  })

  describe("await_condition", () => {
    it("files external-event awaits with exact event provenance and no human obligation", async () => {
      const recordPath = path.join(agentRoot, "external-events", "caretaker", "usenet", "event-1.json")
      const eventCtx = {
        context: { friend: { id: "owner" } },
        currentExternalEvent: { schemaVersion: 1, recordPath, agent: "caretaker", source: "usenet", eventId: "event-1", generation: 2, observationRevision: "revision-1", claimOwner: "worker" },
      } as any
      // Cadence alone can never be bound to the event's disposition, so it is refused before anything is written.
      expect(parse(await fileAwaitDef.handler({ name: "unsafe_event_wait", condition: "later", cadence: "5m" }, eventCtx) as string).code).toBe("event-await-needs-wake-at")
      expect(fs.existsSync(path.join(agentRoot, "awaiting", "unsafe_event_wait.md"))).toBe(false)
      const result = parse(await fileAwaitDef.handler({ name: "unsafe_event_wait", condition: "later", cadence: "5m", wake_at: "2099-01-01T00:00:00Z" }, eventCtx) as string)

      expect(result.filed).toBe("unsafe_event_wait")
      // The receipt names the exact disposition that keeps the Await alive.
      expect(result.disposition).toEqual({ nextWake: "at", awaitId: "unsafe_event_wait", wakeAt: "2099-01-01T00:00:00.000Z" })
      const content = fs.readFileSync(path.join(agentRoot, "awaiting", "unsafe_event_wait.md"), "utf8")
      expect(content).toContain("filed_from: external-event")
      expect(content).toContain("alert: null")
      expect(content).toContain("filed_for_friend_id: owner")
      expect(content).toContain(`filed_from_key: ${recordPath}`)
      expect(content).toContain("request_id: null")
      expect(content).not.toContain("obligation_id:")
    })

    it("authorizes an external-event await only for its exact handled disposition and wake time", () => {
      const eventRoot = path.join(agentRoot, "external-events")
      const first = recordExternalEvent({ agent: "caretaker", source: "usenet", eventType: "credit.low", eventId: "event-1" }, { root: eventRoot })
      const claim = claimExternalEvent(first.recordPath, { owner: "worker", expectedVersion: first.version, expectedGeneration: first.generation })
      commitExternalEventDisposition(first.recordPath, {
        owner: "worker", expectedVersion: claim.version, expectedGeneration: claim.generation,
        disposition: { classifiedRevision: first.observationRevision, classification: "snoozed", stewardPolicy: { kind: "none" }, decision: "silent", reason: "Wait.", nextWake: { kind: "at", at: "2026-08-30T17:00:00.000Z" }, careId: null, awaitId: "event-wait", actionRefs: [], verificationRefs: [] },
      })

      expect(hasActiveExternalEventAwait("caretaker", { recordPath: first.recordPath, awaitName: "event-wait", wakeAt: "2026-08-30T17:00:00.000Z" }, eventRoot)).toBe(true)
      expect(hasActiveExternalEventAwait("caretaker", { recordPath: first.recordPath, awaitName: "event-wait", wakeAt: "2026-08-30T17:01:00.000Z" }, eventRoot)).toBe(false)
      expect(hasActiveExternalEventAwait("caretaker", { recordPath: first.recordPath, awaitName: "other", wakeAt: "2026-08-30T17:00:00.000Z" }, eventRoot)).toBe(false)

      const second = recordExternalEvent({ agent: "caretaker", source: "storage", eventType: "credit.low", eventId: "event-2" }, { root: eventRoot })
      const secondClaim = claimExternalEvent(second.recordPath, { owner: "worker-2", expectedVersion: second.version, expectedGeneration: second.generation })
      commitExternalEventDisposition(second.recordPath, {
        owner: "worker-2", expectedVersion: secondClaim.version, expectedGeneration: secondClaim.generation,
        disposition: { classifiedRevision: second.observationRevision, classification: "snoozed", stewardPolicy: { kind: "none" }, decision: "silent", reason: "Wait.", nextWake: { kind: "at", at: "2026-08-30T17:00:00.000Z" }, careId: null, awaitId: "event-wait", actionRefs: [], verificationRefs: [] },
      })
      expect(hasActiveExternalEventAwait("caretaker", { recordPath: first.recordPath, awaitName: "event-wait", wakeAt: "2026-08-30T17:00:00.000Z" }, eventRoot)).toBe(true)

      const changed = readExternalEventRecord(first.recordPath)
      fs.writeFileSync(first.recordPath, JSON.stringify({ ...changed, executionState: "received", disposition: null }), "utf8")
      expect(hasActiveExternalEventAwait("caretaker", { recordPath: first.recordPath, awaitName: "event-wait", wakeAt: "2026-08-30T17:00:00.000Z" }, eventRoot)).toBe(false)
    })

    it("does not classify an unreadable exact external-event record as stale", () => {
      const eventRoot = path.join(agentRoot, "external-events")
      const event = recordExternalEvent({ agent: "caretaker", source: "usenet", eventType: "credit.low", eventId: "event-corrupt" }, { root: eventRoot })
      fs.writeFileSync(event.recordPath, "{not-json", "utf8")

      expect(() => hasActiveExternalEventAwait("caretaker", { recordPath: event.recordPath, awaitName: "event-wait", wakeAt: "2026-08-30T17:00:00.000Z" }, eventRoot)).toThrow()
    })

    it("files a new await with required fields", async () => {
      const ctx = { currentSession: { friendId: "ari", channel: "bluebubbles", key: "+15551112222;-;ari", sessionPath: "" } }
      const result = parse(await fileAwaitDef.handler(
        { name: "hey_export", condition: "HEY export visible", cadence: "5m" },
        ctx as any,
      ) as string)
      expect(result.filed).toBe("hey_export")

      const filePath = path.join(agentRoot, "awaiting", "hey_export.md")
      expect(fs.existsSync(filePath)).toBe(true)
      const content = fs.readFileSync(filePath, "utf-8")
      expect(content).toContain("condition: HEY export visible")
      expect(content).toContain("cadence: 5m")
      expect(content).toContain("status: pending")
      expect(content).toContain("alert: bluebubbles") // inherited from currentSession.channel
      expect(content).toContain("filed_for_friend_id: ari")
    })

    it("binds a relationship await to the exact durable request obligation and return route", async () => {
      const ctx = {
        currentSession: { friendId: "sibling", channel: "telegram", key: "telegram:777:888", sessionPath: "/tmp/session.json" },
        relationshipAuthorization: {
          requestId: "telegram-inbound:request-1",
          authorizedContextScopes: ["own_requests"],
          advertisedToolNames: ["await_condition"],
          authorizeTool: vi.fn(),
        },
      }
      await fileAwaitDef.handler({ name: "movie_ready", condition: "Requested movie is available", cadence: "5m", max_age: "2h" }, ctx as any)

      const awaitText = fs.readFileSync(path.join(agentRoot, "awaiting", "movie_ready.md"), "utf8")
      expect(awaitText).toContain("request_id: telegram-inbound:request-1")
      expect(awaitText).toContain("filed_from_key: telegram:777:888")
      const obligations = fs.readdirSync(path.join(agentRoot, "arc", "obligations")).filter((name) => name.endsWith(".json"))
        .map((name) => JSON.parse(fs.readFileSync(path.join(agentRoot, "arc", "obligations", name), "utf8")))
      expect(obligations).toHaveLength(1)
      expect(obligations[0]).toMatchObject({
        origin: { friendId: "sibling", channel: "telegram", key: "telegram:777:888" },
        owedTo: { friendId: "sibling", channel: "telegram", key: "telegram:777:888" },
        requestId: "telegram-inbound:request-1",
        currentArtifact: "awaiting/movie_ready.md",
        status: "pending",
      })
      expect(awaitText).toContain(`obligation_id: ${obligations[0].id}`)
    })

    it("uses explicit alert + mode + max_age + body", async () => {
      const result = parse(await fileAwaitDef.handler(
        {
          name: "hey_export",
          condition: "x",
          cadence: "5m",
          alert: "teams",
          mode: "quick",
          max_age: "24h",
          body: "what would count as ready",
        },
        undefined,
      ) as string)
      expect(result.filed).toBe("hey_export")

      const content = fs.readFileSync(path.join(agentRoot, "awaiting", "hey_export.md"), "utf-8")
      expect(content).toContain("alert: teams")
      expect(content).toContain("mode: quick")
      expect(content).toContain("max_age: 24h")
      expect(content).toContain("what would count as ready")
    })

    it("persists a canonical future wake time", async () => {
      await fileAwaitDef.handler({ name: "scheduled", condition: "x", cadence: "5m", wake_at: "2099-08-30T01:00:00.000Z" }, undefined)
      expect(fs.readFileSync(path.join(agentRoot, "awaiting", "scheduled.md"), "utf8")).toContain("wake_at: 2099-08-30T01:00:00.000Z")
      // The alpha.910 replay's forms: a zone without milliseconds, or an offset, is stored canonically.
      await fileAwaitDef.handler({ name: "scheduled_z", condition: "x", cadence: "5m", wake_at: "2099-08-30T01:00:00Z" }, undefined)
      expect(fs.readFileSync(path.join(agentRoot, "awaiting", "scheduled_z.md"), "utf8")).toContain("wake_at: 2099-08-30T01:00:00.000Z")
      await fileAwaitDef.handler({ name: "scheduled_offset", condition: "x", cadence: "5m", wake_at: "2099-08-30T03:00:00+02:00" }, undefined)
      expect(fs.readFileSync(path.join(agentRoot, "awaiting", "scheduled_offset.md"), "utf8")).toContain("wake_at: 2099-08-30T01:00:00.000Z")
    })

    it("caps oversized agent-authored condition and body text while preserving markdown", async () => {
      const oversizedCondition = makeOversizedAgentContent("await condition ")
      const oversizedBody = makeOversizedAgentContent("await body ")
      const result = parse(await fileAwaitDef.handler(
        {
          name: "oversized",
          condition: oversizedCondition,
          cadence: "5m",
          body: oversizedBody,
        },
        undefined,
      ) as string)
      expect(result.filed).toBe("oversized")

      const content = fs.readFileSync(path.join(agentRoot, "awaiting", "oversized.md"), "utf-8")
      expect(content.includes(expectedTruncationMarker(oversizedCondition))).toBe(true)
      expect(content.includes(expectedTruncationMarker(oversizedBody))).toBe(true)
      expect(content).toContain(`condition: ${expectedCappedContent(oversizedCondition)}`)
      expect(content).toContain("---\n")
      expect(content).toContain(expectedCappedContent(oversizedBody))
    })

    it("falls back to mode=full for unknown mode", async () => {
      await fileAwaitDef.handler({ name: "x", condition: "c", cadence: "5m", mode: "weird" }, undefined)
      const content = fs.readFileSync(path.join(agentRoot, "awaiting", "x.md"), "utf-8")
      expect(content).toContain("mode: full")
    })

    it("rejects empty name", async () => {
      const result = parse(await fileAwaitDef.handler({ name: "", condition: "c", cadence: "5m" }, undefined) as string)
      expect(result.error).toMatch(/required/)
    })

    it("rejects name with invalid chars", async () => {
      const result = parse(await fileAwaitDef.handler({ name: "bad name!", condition: "c", cadence: "5m" }, undefined) as string)
      expect(result.error).toMatch(/alphanumeric/)
    })

    it("rejects missing condition", async () => {
      const result = parse(await fileAwaitDef.handler({ name: "x", condition: "  ", cadence: "5m" }, undefined) as string)
      expect(result.error).toMatch(/condition is required/)
    })

    it("rejects missing cadence", async () => {
      const result = parse(await fileAwaitDef.handler({ name: "x", condition: "c", cadence: "" }, undefined) as string)
      expect(result.error).toMatch(/cadence is required/)
    })

    it("rejects duplicate name", async () => {
      await fileAwaitDef.handler({ name: "x", condition: "c", cadence: "5m" }, undefined)
      const result = parse(await fileAwaitDef.handler({ name: "x", condition: "c", cadence: "5m" }, undefined) as string)
      expect(result.error).toMatch(/already exists/)
    })

    it.each(["not-a-date", "2026-10-12T12:09:00", "2026-99-99T00:00:00Z"])("rejects wake_at %s that is not an ISO timestamp with a zone", async (wakeAt) => {
      const result = parse(await fileAwaitDef.handler({ name: `wake_${wakeAt.length}`, condition: "c", cadence: "5m", wake_at: wakeAt }, undefined) as string)
      expect(result.error).toMatch(/ISO timestamp with a time zone/)
    })

    it("cleans up a newly-created obligation when the await file cannot be written", async () => {
      const awaiting = path.join(agentRoot, "awaiting")
      fs.mkdirSync(awaiting, { recursive: true })
      fs.chmodSync(awaiting, 0o500)
      const ctx = {
        currentSession: { friendId: "sibling", channel: "telegram", key: "telegram:777:888", sessionPath: "/tmp/session.json" },
        relationshipAuthorization: { requestId: "request-write-fail", authorizedContextScopes: ["own_requests"], advertisedToolNames: ["await_condition"], authorizeTool: vi.fn() },
      }
      await expect(fileAwaitDef.handler({ name: "write_fail", condition: "c", cadence: "5m" }, ctx as any)).rejects.toThrow()
      fs.chmodSync(awaiting, 0o700)
      expect(readVerifiedPendingObligations(agentRoot)).toEqual([])
    })

    it("propagates an unbound await write failure without obligation cleanup", async () => {
      const awaiting = path.join(agentRoot, "awaiting")
      fs.mkdirSync(awaiting, { recursive: true })
      fs.chmodSync(awaiting, 0o500)
      await expect(fileAwaitDef.handler({ name: "unbound_write_fail", condition: "c", cadence: "5m" }, undefined)).rejects.toThrow()
      fs.chmodSync(awaiting, 0o700)
      expect(readVerifiedPendingObligations(agentRoot)).toEqual([])
    })

    it("defaults filed_from to 'unknown' when no session context", async () => {
      await fileAwaitDef.handler({ name: "x", condition: "c", cadence: "5m" }, undefined)
      const content = fs.readFileSync(path.join(agentRoot, "awaiting", "x.md"), "utf-8")
      expect(content).toContain("filed_from: unknown")
    })
  })

  describe("resolve_await", () => {
    async function file(name: string) {
      await fileAwaitDef.handler(
        { name, condition: "c", cadence: "5m", alert: "bluebubbles" },
        { currentSession: { friendId: "ari", channel: "bluebubbles", key: "+15551112222;-;ari", sessionPath: "" } } as any,
      )
    }

    it("exposes the verdict enum and says still pending is no", () => {
      const fn = resolveAwaitDef.tool.function as any
      expect(fn.parameters.properties.verdict.enum).toEqual(["yes", "no", "ask_owner", "correction"])
      expect(fn.description).toContain("not yet")
    })

    it("the managed house-care sweep can only ever be resolved 'no', and never cancelled", async () => {
      for (const verdict of ["yes", "ask_owner"]) {
        const result = parse(await resolveAwaitDef.handler({ name: "house-care-sweep.md", verdict, observation: "x" }, undefined) as string)
        expect(String(result.error)).toContain("never resolves")
      }
      expect(String(parse(cancelAwaitDef.handler({ name: "house-care-sweep" }, undefined) as string).error)).toContain("cannot be cancelled")
      expect(String(parse(await resolveAwaitDef.handler({ name: "house-care-sweep", verdict: "no", observation: "quiet" }, undefined) as string).error ?? "")).not.toContain("never resolves")
    })

    it("a bad verdict returns an explicit error and records nothing", async () => {
      await file("bad_verdict")
      const result = parse(await resolveAwaitDef.handler({ name: "bad_verdict", verdict: "pending", observation: "not yet" }, undefined) as string)
      expect(result.error).toBe('verdict must be exactly "yes", "no", "ask_owner", or "correction" (got "pending"); use "no" with an observation while still waiting')
      expect(fs.existsSync(path.join(agentRoot, "state", "awaits", "bad_verdict.json"))).toBe(false)
      expect(fs.existsSync(path.join(agentRoot, "awaiting", "bad_verdict.md"))).toBe(true)
    })

    it("verdict=yes archives + alerts", async () => {
      await file("hey_export")
      const result = parse(await resolveAwaitDef.handler(
        { name: "hey_export", verdict: "yes", observation: "download appeared" },
        undefined,
      ) as string)
      expect(result.verdict).toBe("yes")
      expect(result.archived).toContain("/.done/hey_export.md")
      expect(fs.existsSync(path.join(agentRoot, "awaiting", "hey_export.md"))).toBe(false)
      expect(fs.existsSync(path.join(agentRoot, "awaiting", ".done", "hey_export.md"))).toBe(true)
      const content = readDoneFile(agentRoot, "hey_export")
      expect(content).toContain("status: resolved")
      expect(content).toContain("resolution_observation: download appeared")
      expect(mockDeliverAwaitAlert).toHaveBeenCalledWith(expect.objectContaining({
        reason: "resolved",
        observation: "download appeared",
      }))
    })

    it("advances the exact handled external event linked to the resolved await", async () => {
      const previousHome = process.env.HOME
      process.env.HOME = agentRoot
      try {
        const first = recordExternalEvent({ agent: "slugger", source: "guard", eventType: "health.observed", eventId: "books", observationRevision: "rev-1" }, { root: getExternalEventRoot() })
        const claimed = claimExternalEvent(first.recordPath, { owner: "lease-1", expectedVersion: first.version, expectedGeneration: 1 })
        const handled = commitExternalEventDisposition(first.recordPath, {
          owner: "lease-1", expectedVersion: claimed.version, expectedGeneration: 1,
          disposition: {
            classifiedRevision: "rev-1", classification: "snoozed", stewardPolicy: { kind: "current", key: "service:books", version: 1 }, decision: "silent",
            reason: "Check again later.", nextWake: { kind: "at", at: "2026-08-30T12:00:00.000Z" }, careId: null, awaitId: "books-recheck", actionRefs: [], verificationRefs: [],
          },
        })
        await fileAwaitDef.handler({ name: "books-recheck", condition: "The recheck time has arrived", cadence: "5m", wake_at: "2026-08-30T12:00:00.000Z" }, {
          context: { friend: { id: "owner" } },
          currentExternalEvent: claimed,
        } as any)
        await resolveAwaitDef.handler({ name: "books-recheck", verdict: "yes", observation: "recheck time reached" }, {
          currentSession: { friendId: "owner", channel: "external-event", key: handled.recordPath, sessionPath: "/private/session.json" },
          relationshipAuthorization: { profileId: "sample-event", authorizedContextScopes: [], advertisedToolNames: ["resolve_await"], authorizeTool: vi.fn() },
        } as any)

        expect(readExternalEventRecord(handled.recordPath)).toMatchObject({ executionState: "queued", generation: 2, disposition: null })
      } finally {
        if (previousHome === undefined) delete process.env.HOME
        else process.env.HOME = previousHome
      }
    })

    it.each([["old-caretaker", "caretaker"], ["caretaker", "old-caretaker"]] as const)("resolves an await filed as %s after the running agent (%s) took over the event folder", async (filedAs, runningAs) => {
      const previousHome = process.env.HOME
      process.env.HOME = agentRoot
      mockGetAgentName.mockReturnValue(filedAs)
      try {
        const root = getExternalEventRoot()
        const first = recordExternalEvent({ agent: filedAs, source: "guard", eventType: "health.observed", eventId: "books", observationRevision: "rev-1" }, { root })
        const claimed = claimExternalEvent(first.recordPath, { owner: "lease-1", expectedVersion: first.version, expectedGeneration: 1 })
        commitExternalEventDisposition(first.recordPath, {
          owner: "lease-1", expectedVersion: claimed.version, expectedGeneration: 1,
          disposition: {
            classifiedRevision: "rev-1", classification: "snoozed", stewardPolicy: { kind: "none" }, decision: "silent",
            reason: "Check again later.", nextWake: { kind: "at", at: "2026-08-30T12:00:00.000Z" }, careId: null, awaitId: "books-recheck", actionRefs: [], verificationRefs: [],
          },
        })
        await fileAwaitDef.handler({ name: "books-recheck", condition: "The recheck time has arrived", cadence: "5m", wake_at: "2026-08-30T12:00:00.000Z" }, {
          context: { friend: { id: "owner" } },
          currentExternalEvent: claimed,
        } as any)
        expect(fs.readFileSync(path.join(agentRoot, "awaiting", "books-recheck.md"), "utf8")).toContain(`filed_from_key: ${first.recordPath}`)

        // The release under the other name starts and takes over the folder; the Await still names the old path.
        expect(prepareProductExternalEvents(root, [runningAs])).toBe("adopted")
        mockGetAgentName.mockReturnValue(runningAs)
        const moved = path.join(root, runningAs, "guard", "books.json")
        expect(externalEventAwaitRecordPath(runningAs, first.recordPath, root)).toBe(moved)
        expect(hasActiveExternalEventAwait(runningAs, { recordPath: first.recordPath, awaitName: "books-recheck", wakeAt: "2026-08-30T12:00:00.000Z" }, root)).toBe(true)

        const result = parse(await resolveAwaitDef.handler({ name: "books-recheck", verdict: "yes", observation: "recheck time reached" }, {
          currentSession: { friendId: "owner", channel: "external-event", key: first.recordPath, sessionPath: "/private/session.json" },
        } as any) as string)
        expect(result.advancedExternalEvents).toEqual([moved])
        expect(readExternalEventRecord(moved)).toMatchObject({ agent: runningAs, executionState: "queued", generation: 2, disposition: null })
      } finally {
        prepareProductExternalEvents("/nonexistent", [])
        if (previousHome === undefined) delete process.env.HOME
        else process.env.HOME = previousHome
      }
    })

    it("looks an event Await's record up under the other name only between Butler names", () => {
      const root = path.join(agentRoot, "external-events")
      const sanctuaryKey = path.join(root, "caretaker", "guard", "books.json")
      // Not a Butler, the same name, a key outside the Butler folders, or a record still where it was: the key is used as is.
      expect(externalEventAwaitRecordPath("slugger", sanctuaryKey, root)).toBe(sanctuaryKey)
      expect(externalEventAwaitRecordPath("caretaker", sanctuaryKey, root)).toBe(sanctuaryKey)
      expect(externalEventAwaitRecordPath("caretaker", path.join(root, "slugger", "guard", "books.json"), root)).toBe(path.join(root, "slugger", "guard", "books.json"))
      expect(externalEventAwaitRecordPath("caretaker", path.join(agentRoot, "elsewhere.json"), root)).toBe(path.join(agentRoot, "elsewhere.json"))
      fs.mkdirSync(path.dirname(sanctuaryKey), { recursive: true })
      fs.writeFileSync(sanctuaryKey, "{}")
      expect(externalEventAwaitRecordPath("caretaker", sanctuaryKey, root)).toBe(sanctuaryKey)
      fs.rmSync(sanctuaryKey)
      expect(externalEventAwaitRecordPath("caretaker", sanctuaryKey, root)).toBe(path.join(root, "caretaker", "guard", "books.json"))
      expect(externalEventAwaitRecordPath("caretaker", path.join(root, "caretaker", "guard", "books.json"), root)).toBe(sanctuaryKey)
    })

    it("verdict=no records observation, does not archive", async () => {
      await file("hey_export")
      const result = parse(await resolveAwaitDef.handler(
        { name: "hey_export", verdict: "no", observation: "no sign yet" },
        undefined,
      ) as string)
      expect(result.verdict).toBe("no")
      expect(result.recorded).toBe(true)
      expect(fs.existsSync(path.join(agentRoot, "awaiting", "hey_export.md"))).toBe(true)

      // runtime state recorded
      const state = JSON.parse(fs.readFileSync(path.join(agentRoot, "state", "awaits", "hey_export.json"), "utf-8")) as Record<string, unknown>
      expect(state.last_observation).toBe("no sign yet")
      expect(state.checked_count).toBe(1)
    })

    it("verdict=no caps oversized observation in runtime state JSON", async () => {
      await file("hey_export")
      const oversized = makeOversizedAgentContent("await observation ")
      const result = parse(await resolveAwaitDef.handler(
        { name: "hey_export", verdict: "no", observation: oversized },
        undefined,
      ) as string)

      expect(result.verdict).toBe("no")
      expect(result.recorded).toBe(true)

      const raw = fs.readFileSync(path.join(agentRoot, "state", "awaits", "hey_export.json"), "utf-8")
      const state = JSON.parse(raw) as Record<string, unknown>
      expectCappedAgentContent(state.last_observation as string, oversized)
      expect(state.checked_count).toBe(1)
    })

    it("rejects unknown await", async () => {
      const result = parse(await resolveAwaitDef.handler(
        { name: "nope", verdict: "yes", observation: "x" },
        undefined,
      ) as string)
      expect(result.error).toMatch(/not found/)
    })

    it("rejects invalid name", async () => {
      const result = parse(await resolveAwaitDef.handler(
        { name: "bad name!", verdict: "yes", observation: "x" },
        undefined,
      ) as string)
      expect(result.error).toMatch(/alphanumeric/)
    })

    it("rejects invalid verdict", async () => {
      await file("hey_export")
      const result = parse(await resolveAwaitDef.handler(
        { name: "hey_export", verdict: "maybe", observation: "x" },
        undefined,
      ) as string)
      expect(result.error).toMatch(/verdict/)
    })

    it("rejects missing observation", async () => {
      await file("hey_export")
      const result = parse(await resolveAwaitDef.handler(
        { name: "hey_export", verdict: "yes", observation: "" },
        undefined,
      ) as string)
      expect(result.error).toMatch(/observation is required/)
    })

    it("rejects resolving an already-archived await", async () => {
      await file("hey_export")
      await resolveAwaitDef.handler({ name: "hey_export", verdict: "yes", observation: "ok" }, undefined)
      // Second call: file no longer exists in awaiting/
      const result = parse(await resolveAwaitDef.handler(
        { name: "hey_export", verdict: "yes", observation: "ok" },
        undefined,
      ) as string)
      expect(result.error).toMatch(/not found/)
    })

    it("catches alert delivery errors without failing the resolution", async () => {
      mockDeliverAwaitAlert.mockRejectedValueOnce(new Error("delivery boom"))
      await file("hey_export")
      const result = parse(await resolveAwaitDef.handler(
        { name: "hey_export", verdict: "yes", observation: "ok" },
        undefined,
      ) as string)
      expect(result.verdict).toBe("yes")
      expect(result.alert).toBeNull()
      expect(fs.existsSync(path.join(agentRoot, "awaiting", ".done", "hey_export.md"))).toBe(true)
    })

    it("rejects resolving a non-pending await (manually-edited file)", async () => {
      // Write a non-pending file directly to simulate a tampered/stuck file
      fs.mkdirSync(path.join(agentRoot, "awaiting"), { recursive: true })
      fs.writeFileSync(
        path.join(agentRoot, "awaiting", "weird.md"),
        ["---", "condition: c", "cadence: 5m", "status: resolved", "---", "", ""].join("\n"),
        "utf-8",
      )
      const result = parse(await resolveAwaitDef.handler(
        { name: "weird", verdict: "yes", observation: "ok" },
        undefined,
      ) as string)
      expect(result.error).toMatch(/not pending/)
    })

    it("reports skipped alert (attempted=false)", async () => {
      mockDeliverAwaitAlert.mockResolvedValueOnce({ attempted: false, skipped: "no session key" })
      await file("hey_export")
      const result = parse(await resolveAwaitDef.handler(
        { name: "hey_export", verdict: "yes", observation: "ok" },
        undefined,
      ) as string)
      expect(result.verdict).toBe("yes")
      const alert = result.alert as Record<string, unknown>
      expect(alert.attempted).toBe(false)
      expect(alert.status).toBeNull()
      expect(alert.skipped).toBe("no session key")
    })

    it("catches alert delivery errors (non-Error throw)", async () => {
      mockDeliverAwaitAlert.mockRejectedValueOnce("string-error")
      await file("hey_export")
      const result = parse(await resolveAwaitDef.handler(
        { name: "hey_export", verdict: "yes", observation: "ok" },
        undefined,
      ) as string)
      expect(result.verdict).toBe("yes")
    })

    it.each([new Error("request delivery boom"), "request-string-boom"])("keeps a request-bound await pending when delivery throws", async (failure) => {
      const ctx = {
        currentSession: { friendId: "sibling", channel: "telegram", key: "telegram:777:888", sessionPath: "/tmp/session.json" },
        relationshipAuthorization: { requestId: `request-${typeof failure}`, authorizedContextScopes: ["own_requests"], advertisedToolNames: ["await_condition"], authorizeTool: vi.fn() },
      }
      await fileAwaitDef.handler({ name: `request_${typeof failure}`, condition: "c", cadence: "5m" }, ctx as any)
      mockDeliverAwaitAlert.mockRejectedValueOnce(failure)
      const result = parse(await resolveAwaitDef.handler({ name: `request_${typeof failure}`, verdict: "yes", observation: "ready" }, undefined) as string)
      expect(result).toMatchObject({ verdict: "yes", archived: null, alert: null, advancedExternalEvents: [] })
      expect(result.note).toBe(`Not sent yet (the send failed). The await stays open and I retry the send on its next check. I can also tell sibling myself on telegram, then cancel_await "request_${typeof failure}".`)
      expect(fs.existsSync(path.join(agentRoot, "awaiting", `request_${typeof failure}.md`))).toBe(true)
    })

    it("reports a request-bound skipped delivery without archiving", async () => {
      const ctx = {
        currentSession: { friendId: "sibling", channel: "telegram", key: "telegram:777:888", sessionPath: "/tmp/session.json" },
        relationshipAuthorization: { requestId: "request-skipped", authorizedContextScopes: ["own_requests"], advertisedToolNames: ["await_condition"], authorizeTool: vi.fn() },
      }
      await fileAwaitDef.handler({ name: "request_skipped", condition: "c", cadence: "5m" }, ctx as any)
      mockDeliverAwaitAlert.mockResolvedValueOnce({ attempted: false })
      const result = parse(await resolveAwaitDef.handler({ name: "request_skipped", verdict: "yes", observation: "ready" }, undefined) as string)
      expect(result.alert).toEqual({ attempted: false, status: null, skipped: null })
      expect(result.archived).toBeNull()
    })
  })

  describe("cancel_await", () => {
    async function file(name: string) {
      await fileAwaitDef.handler(
        { name, condition: "c", cadence: "5m", alert: "bluebubbles" },
        { currentSession: { friendId: "ari", channel: "bluebubbles", key: "x", sessionPath: "" } } as any,
      )
    }

    it("cancels with reason", async () => {
      await file("hey_export")
      const result = parse(await cancelAwaitDef.handler({ name: "hey_export", reason: "nevermind" }, undefined) as string)
      expect(result.canceled).toBe("hey_export")
      const content = readDoneFile(agentRoot, "hey_export")
      expect(content).toContain("status: canceled")
      expect(content).toContain("cancel_reason: nevermind")
    })

    it("cancels without reason", async () => {
      await file("hey_export")
      const result = parse(await cancelAwaitDef.handler({ name: "hey_export" }, undefined) as string)
      expect(result.canceled).toBe("hey_export")
      const content = readDoneFile(agentRoot, "hey_export")
      expect(content).toContain("status: canceled")
      expect(content).not.toContain("cancel_reason:")
    })

    it("cancels with whitespace reason (treated as no reason)", async () => {
      await file("hey_export")
      await cancelAwaitDef.handler({ name: "hey_export", reason: "   " }, undefined)
      const content = readDoneFile(agentRoot, "hey_export")
      expect(content).not.toContain("cancel_reason:")
    })

    it("rejects unknown await", async () => {
      const result = parse(await cancelAwaitDef.handler({ name: "nope" }, undefined) as string)
      expect(result.error).toMatch(/not found/)
    })

    it("rejects invalid name", async () => {
      const result = parse(await cancelAwaitDef.handler({ name: "bad name!" }, undefined) as string)
      expect(result.error).toMatch(/alphanumeric/)
    })

    it("rejects canceling a non-pending await (manually-edited file)", async () => {
      fs.mkdirSync(path.join(agentRoot, "awaiting"), { recursive: true })
      fs.writeFileSync(
        path.join(agentRoot, "awaiting", "weird.md"),
        ["---", "condition: c", "cadence: 5m", "status: resolved", "---", "", ""].join("\n"),
        "utf-8",
      )
      const result = parse(await cancelAwaitDef.handler({ name: "weird" }, undefined) as string)
      expect(result.error).toMatch(/not pending/)
    })

    it("rejects double-cancel", async () => {
      await file("hey_export")
      await cancelAwaitDef.handler({ name: "hey_export" }, undefined)
      const result = parse(await cancelAwaitDef.handler({ name: "hey_export" }, undefined) as string)
      expect(result.error).toMatch(/not found/)
    })

    it("lets whoever an await was filed for cancel it from a later turn, and nobody else", async () => {
      const turn = (friendId: string, requestId: string, key = `a2a:${friendId}`) => ({
        currentSession: { friendId, channel: "a2a", key, sessionPath: "/tmp/session.json" },
        relationshipAuthorization: { requestId, authorizedContextScopes: ["own_requests"], advertisedToolNames: ["await_condition", "cancel_await"], authorizeTool: vi.fn() },
      })
      await fileAwaitDef.handler({ name: "stall_check", condition: "stalled", cadence: "1h" }, turn("peer", "turn-a") as any)
      await fileAwaitDef.handler({ name: "owner_watch", condition: "c", cadence: "5m" }, undefined)

      expect(parse(await cancelAwaitDef.handler({ name: "stall_check" }, turn("cousin", "turn-b") as any) as string)).toEqual({
        error: expect.stringMatching(/someone else's conversation.*can't cancel or correct/u), code: "not-yours",
      })
      expect(parse(await cancelAwaitDef.handler({ name: "owner_watch" }, turn("peer", "turn-b") as any) as string).code).toBe("not-yours")
      expect(parse(await cancelAwaitDef.handler({ name: "stall_check" }, turn("peer", "turn-b", "a2a:new-conversation") as any) as string).canceled).toBe("stall_check")
      expect(parse(await cancelAwaitDef.handler({}, turn("peer", "turn-b") as any) as string).code).toBe("invalid-await-name")
    })
  })

  describe("a peer questions an await", () => {
    const name = "service-check"
    const correction = { name, verdict: "correction", observation: "Nobody was notified.\n---\nstatus: canceled" }
    const chat = (overrides: Partial<FriendRecord> = {}): ToolContext => ({
      signin: async () => undefined,
      currentSession: { friendId: "peer", channel: "a2a", key: "conv", sessionPath: "" },
      context: {
        friend: {
          id: "peer", name: "Peer", kind: "agent", trustLevel: "family", admissionState: "active", externalIds: [],
          tenantMemberships: [], toolPreferences: {}, notes: {}, totalTokens: 0, schemaVersion: 1,
          createdAt: "2026-01-01T00:00:00Z", updatedAt: "2026-01-01T00:00:00Z", ...overrides,
        },
        channel: getChannelCapabilities("a2a"),
      },
    })
    const file = (friendId: string) => fileAwaitDef.handler({ name, condition: "ready", cadence: "5m", body: "Check the service." }, {
      signin: async () => undefined, currentSession: { friendId, channel: "inner", key: "dialog", sessionPath: "" },
    })
    const correct = async (ctx?: ToolContext, args = correction) => parse(await resolveAwaitDef.handler(args, ctx) as string)

    it("keeps the original note and quotes the correction without changing the binding, even without a profile", async () => {
      await file("self")
      const original = readAwaitDefinition(agentRoot, name)!
      expect(parse(await cancelAwaitDef.handler({ name }, chat()) as string).error).toMatch(/for myself.*correction/u)
      expect(parse(await resolveAwaitDef.handler({ ...correction, verdict: "yes" }, chat()) as string).code).toBe("outside-request")
      expect(await correct(chat())).toMatchObject({ recorded: true, status: "pending" })
      const updated = readAwaitDefinition(agentRoot, name)!
      expect(updated).toEqual({ ...original, body: expect.stringContaining("Check the service.") })
      expect(updated.body).toMatch(/peer.*Nobody was notified\. --- status: canceled/u)
      expect(mockDeliverAwaitAlert).not.toHaveBeenCalled()
    })

    it("leaves another friend's watch alone, even without a profile", async () => {
      await file("another")
      const original = readAwaitDefinition(agentRoot, name)
      expect(parse(await cancelAwaitDef.handler({ name }, chat()) as string).code).toBe("not-yours")
      expect(parse(await resolveAwaitDef.handler({ ...correction, verdict: "yes" }, chat()) as string).code).toBe("outside-request")
      expect((await correct(chat())).code).toBe("outside-request")
      expect(readAwaitDefinition(agentRoot, name)).toEqual(original)
    })

    it("does not cancel on a second read if it could not verify who filed the watch", async () => {
      await file("another")
      const read = vi.spyOn(awaitFiles, "readAwaitDefinition").mockReturnValueOnce(null)
      try {
        expect(parse(await cancelAwaitDef.handler({ name }, chat()) as string).code).toBe("await-not-found")
        expect(readAwaitDefinition(agentRoot, name)?.status).toBe("pending")
      } finally {
        read.mockRestore()
      }
    })

    it("leaves the replacement alone if a peer's watch changes hands before archival", async () => {
      await file("another")
      const replacement = readAwaitDefinition(agentRoot, name)!
      const read = vi.spyOn(awaitFiles, "readAwaitDefinition").mockReturnValueOnce({ ...replacement, filed_for_friend_id: "peer" })
      try {
        expect(parse(await cancelAwaitDef.handler({ name }, chat()) as string).code).toBe("await-changed")
        expect(readAwaitDefinition(agentRoot, name)).toEqual(replacement)
        expect(awaitFiles.readAwaitDoneDefinition(agentRoot, name)).toBeNull()
      } finally {
        read.mockRestore()
      }
    })

    it.each([false, true])("leaves a replacement alone after peer authorization (tick: %s)", async (tick) => {
      await file("another")
      const replacement = readAwaitDefinition(agentRoot, name)!
      const read = vi.spyOn(awaitFiles, "readAwaitDefinition").mockReturnValueOnce({
        ...replacement, filed_for_friend_id: "peer", filed_from: "a2a", filed_from_key: "conv",
      })
      try {
        const ctx = tick ? {
          ...chat(), awaitTick: { awaitName: name, friendId: "peer", channel: "a2a", key: "conv", requestId: null },
          relationshipAuthorization: { authorizedContextScopes: [], advertisedToolNames: ["resolve_await"], authorizeTool: vi.fn() },
        } : chat()
        expect((await correct(ctx, { ...correction, verdict: "yes" })).code).toBe("await-changed")
        expect(mockDeliverAwaitAlert).not.toHaveBeenCalled()
        expect(readAwaitDefinition(agentRoot, name)).toEqual(replacement)
      } finally {
        read.mockRestore()
      }
    })

    it("keeps a corrected external event pending when the old decision reaches the tool", async () => {
      vi.stubEnv("HOME", agentRoot)
      try {
        const wakeAt = "2099-01-01T00:00:00.000Z"
        const event = recordExternalEvent({ agent: "slugger", source: "guard", eventType: "service", eventId: "books" })
        const lease = claimExternalEvent(event.recordPath, { owner: "fixture", expectedGeneration: event.generation, expectedVersion: event.version })
        await fileAwaitDef.handler({ name, condition: "ready", cadence: "5m", wake_at: wakeAt }, {
          ...chat({ id: "self" }), currentExternalEvent: { ...event, schemaVersion: 1, claimOwner: "fixture" },
        })
        commitExternalEventDisposition(event.recordPath, {
          owner: "fixture", expectedVersion: lease.version, expectedGeneration: lease.generation,
          disposition: { classifiedRevision: event.observationRevision, classification: "snoozed", stewardPolicy: { kind: "none" }, decision: "silent", reason: "Check later.", nextWake: { kind: "at", at: wakeAt }, careId: null, awaitId: name, actionRefs: [], verificationRefs: [] },
        })
        const before = readExternalEventRecord(event.recordPath)
        const seen = readAwaitDefinition(agentRoot, name)!
        expect(await correct(chat())).toMatchObject({ recorded: true })
        const stale = { signin: async () => undefined, autonomousAwaitName: name, awaitNoteIsCurrent: (file: typeof seen) => file.body === seen.body }
        expect((await correct(stale, { ...correction, verdict: "yes" })).code).toBe("await-changed")
        expect(readExternalEventRecord(event.recordPath)).toEqual(before)
        expect(readAwaitDefinition(agentRoot, name)?.status).toBe("pending")
      } finally {
        vi.unstubAllEnvs()
      }
    })

    it.each(["yes", "ask_owner"])("a late %s delivery cannot close a new friend's same-name watch", async (verdict) => {
      const request = (friendId: string): ToolContext => ({
        ...chat({ id: friendId }),
        currentSession: { friendId, channel: "a2a", key: "conv", sessionPath: "" },
        relationshipAuthorization: { requestId: `for-${friendId}`, authorizedContextScopes: [], advertisedToolNames: ["await_condition", "resolve_await", "cancel_await"], authorizeTool: vi.fn() },
      })
      const started = Promise.withResolvers<void>()
      const sent = Promise.withResolvers<void>()
      mockDeliverAwaitAlert.mockImplementationOnce(async () => {
        started.resolve()
        await sent.promise
        return { attempted: true, delivery: { status: "delivered_now" } }
      })
      await fileAwaitDef.handler({ name, condition: "ready", cadence: "5m" }, request("peer"))
      const resolving = resolveAwaitDef.handler({ name, verdict, observation: "ready", question: "Reset?", choices: ["yes", "no"] }, request("peer"))
      await started.promise
      await cancelAwaitDef.handler({ name }, request("peer"))
      await fileAwaitDef.handler({ name, condition: "different", cadence: "5m" }, request("other"))
      sent.resolve()
      expect(parse(await resolving as string).code).toBe("await-changed")
      expect(readAwaitDefinition(agentRoot, name)?.filed_for_friend_id).toBe("other")
      expect(readVerifiedPendingObligations(agentRoot).map((entry) => entry.requestId)).toEqual(["for-other"])
    })

    it("does not unlink a new watch filed while the old one is being archived", async () => {
      await fileAwaitDef.handler({ name, condition: "ready", cadence: "5m" }, chat())
      const active = path.join(agentRoot, "awaiting", `${name}.md`)
      const replacement = fs.readFileSync(active, "utf8").replace("filed_for_friend_id: peer", "filed_for_friend_id: another")
      const write = fs.writeFileSync
      const duringArchive = vi.spyOn(fs, "writeFileSync").mockImplementation((target, data, options) => {
        write(target, data, options)
        if (target === path.join(agentRoot, "awaiting", ".done", `${name}.md`)) write(active, replacement)
      })
      const rename = fs.renameSync
      const interruption = vi.spyOn(fs, "renameSync").mockImplementation((source, target) => {
        rename(source, target)
        if (source === active) throw new Error("interrupted while moving the replacement")
      })
      try {
        expect(parse(await cancelAwaitDef.handler({ name }, chat()) as string).canceled).toBe(name)
        expect(readAwaitDefinition(agentRoot, name)?.filed_for_friend_id).toBe("another")
        expect(awaitFiles.readAwaitDoneDefinition(agentRoot, name)?.status).toBe("canceled")
      } finally {
        interruption.mockRestore()
        duringArchive.mockRestore()
      }
    })

    it("keeps a recoverable record if cancellation stops before removing the pending file", async () => {
      await fileAwaitDef.handler({ name, condition: "ready", cadence: "5m" }, chat())
      const interruption = vi.spyOn(fs, "unlinkSync").mockImplementationOnce(() => { throw new Error("interrupted cancellation") })
      try {
        await expect(cancelAwaitDef.handler({ name }, chat())).rejects.toThrow("interrupted cancellation")
        expect(readAwaitDefinition(agentRoot, name)?.status).toBe("pending")
        expect(awaitFiles.readAwaitDoneDefinition(agentRoot, name)?.status).toBe("canceled")
      } finally {
        interruption.mockRestore()
      }
    })

    it("lets the original filer cancel a watch with a long valid name", async () => {
      const longName = "x".repeat(220)
      await fileAwaitDef.handler({ name: longName, condition: "ready", cadence: "5m" }, chat())
      expect(parse(await cancelAwaitDef.handler({ name: longName }, chat()) as string).canceled).toBe(longName)
      expect(awaitFiles.readAwaitDoneDefinition(agentRoot, longName)?.status).toBe("canceled")
    })

    it("does not accept a correction once the owner question is being sent", async () => {
      await file("self")
      const started = Promise.withResolvers<void>()
      const sent = Promise.withResolvers<void>()
      setAwaitToolDeps({ notifyOwner: () => async () => { started.resolve(); await sent.promise } })
      const asking = resolveAwaitDef.handler({ name, verdict: "ask_owner", observation: "Waiting", question: "Reset?", choices: ["yes", "no"] }, undefined)
      await started.promise
      const late = correct(chat())
      sent.resolve()
      expect(parse(await asking as string).asked).toBe(true)
      expect(await late).toMatchObject({ code: "await-not-found" })
      expect(readDoneFile(agentRoot, name)).not.toContain("Nobody was notified")
    })

    it("does not apply an unscoped yes to a watch filed while the decision waited for cancellation", async () => {
      await file("self")
      const canceling = cancelAwaitDef.handler({ name }, undefined)
      const stale = resolveAwaitDef.handler({ name, verdict: "yes", observation: "old check" }, undefined)
      await canceling
      await file("another")
      expect(parse(await stale as string).code).toBe("await-not-found")
      expect(readAwaitDefinition(agentRoot, name)?.filed_for_friend_id).toBe("another")
      expect(mockDeliverAwaitAlert).not.toHaveBeenCalled()
    })

    it("serializes a plain peer's final archive with competing cancellation and refiling", async () => {
      await fileAwaitDef.handler({ name, condition: "ready", cadence: "5m" }, chat())
      const write = fs.writeFileSync
      let canceling: string | Promise<string> | undefined
      const duringArchive = vi.spyOn(fs, "writeFileSync").mockImplementation((target, data, options) => {
        write(target, data, options)
        if (target === path.join(agentRoot, "awaiting", ".done", `${name}.md`) && String(data).includes("status: resolved")) {
          canceling = cancelAwaitDef.handler({ name }, chat())
        }
      })
      try {
        expect((await correct(chat(), { ...correction, verdict: "yes" })).verdict).toBe("yes")
        expect(parse(await canceling as string).code).toBe("await-not-found")
        await file("another")
        expect(readAwaitDefinition(agentRoot, name)?.filed_for_friend_id).toBe("another")
        expect(awaitFiles.readAwaitDoneDefinition(agentRoot, name)?.status).toBe("resolved")
      } finally {
        duringArchive.mockRestore()
      }
    })

    it("checks for a correction while preparing an owner question, then lets a fresh decision go through", async () => {
      await file("self")
      const notices: string[] = []
      setAwaitToolDeps({ notifyOwner: () => async ({ text }) => { notices.push(text) } })
      const ask = { name, verdict: "ask_owner", observation: "Waiting", question: "Reset the service?", choices: ["yes", "no"] }
      const asking = resolveAwaitDef.handler(ask, undefined)
      expect(await correct(chat())).toMatchObject({ recorded: true })
      expect(parse(await asking as string)).toMatchObject({ code: "await-changed" })
      expect(notices).toHaveLength(0)
      expect(readAwaitDefinition(agentRoot, name)?.status).toBe("pending")
      expect(parse(await resolveAwaitDef.handler({ ...ask, question: "Keep watching?" }, undefined) as string).asked).toBe(true)
      expect(notices).toEqual([expect.stringContaining("Keep watching?")])
    })

    it("cannot promise a correction when the event no longer names that wake", async () => {
      vi.stubEnv("HOME", agentRoot)
      try {
        const event = recordExternalEvent({ agent: "slugger", source: "guard", eventType: "recovered", eventId: "books" })
        await fileAwaitDef.handler({ name, condition: "ready", cadence: "5m", wake_at: "2099-01-01T00:00:00Z" }, {
          ...chat({ id: "self" }), currentExternalEvent: { ...event, schemaVersion: 1, claimOwner: "fixture" },
        })
        const original = readAwaitDefinition(agentRoot, name)
        const refused = parse(await cancelAwaitDef.handler({ name }, chat()) as string)
        expect(refused.error).toMatch(/for myself.*no longer/iu)
        expect(refused.error).not.toContain("resolve_await")
        expect((await correct(chat())).code).toBe("event-inactive")
        expect(readAwaitDefinition(agentRoot, name)).toEqual(original)
        expect(readExternalEventRecord(event.recordPath)).toEqual(event)
      } finally {
        vi.unstubAllEnvs()
      }
    })

    it("still accepts a check on the peer's own unscoped watch", async () => {
      await fileAwaitDef.handler({ name, condition: "ready", cadence: "5m" }, chat())
      expect(await correct(chat(), { ...correction, verdict: "no" })).toMatchObject({ verdict: "no", recorded: true })
    })

    it("requires an active family peer speaking in its own chat, not a tick, relay or rehearsal", async () => {
      await file("self")
      const authorization = { authorizedContextScopes: [], advertisedToolNames: ["cancel_await"], authorizeTool: vi.fn() }
      const tick = { awaitName: "other", friendId: "peer", channel: "a2a", key: "conv", requestId: null }
      const limited = { ...chat(), relationshipAuthorization: authorization }
      expect(parse(await cancelAwaitDef.handler({ name }, limited) as string).error).toMatch(/for myself.*own check/u)
      for (const ctx of [undefined, chat({ trustLevel: "friend" }), chat({ admissionState: "revoked" }), chat({ id: "another" }),
        chat({ kind: "human" }), { ...chat(), awaitTick: tick }, { ...chat(), turnOrigin: "socket" as const },
        { ...chat(), relationshipAuthorization: { ...authorization, relayed: true } }, limited]) {
        expect((await correct(ctx)).code).toBe("outside-request")
      }
      const registry = replayIdentitiesPath(agentRoot)
      fs.mkdirSync(path.dirname(registry), { recursive: true })
      fs.writeFileSync(registry, JSON.stringify({ friends: { peer: {} } }))
      expect((await correct(chat())).code).toBe("outside-request")
      expect(readAwaitDefinition(agentRoot, name)?.body).toBe("Check the service.")
    })

    it("rejects an empty note or invalid target without creating or reopening an await", async () => {
      expect((await correct(chat(), { ...correction, name: "../other" })).code).toBe("invalid-await-name")
      expect((await correct(chat())).code).toBe("await-not-found")
      expect(readAwaitDefinition(agentRoot, name)).toBeNull()
      await file("self")
      expect((await correct(chat(), { ...correction, observation: "  " })).code).toBe("missing-observation")
      expect((await correct(chat(), { ...correction, observation: makeOversizedAgentContent() })).code).toBe("correction-too-long")
      expect(readAwaitDefinition(agentRoot, name)?.body).toBe("Check the service.")
      const filePath = path.join(agentRoot, "awaiting", `${name}.md`)
      fs.writeFileSync(filePath, fs.readFileSync(filePath, "utf8").replace("status: pending", "status: expired"))
      expect((await correct(chat())).code).toBe("await-not-pending")
      fs.mkdirSync(path.join(agentRoot, "awaiting", "unreadable.md"))
      await expect(correct(chat(), { ...correction, name: "unreadable" })).rejects.toThrow()
    })
  })

  describe("relationship resolve_await", () => {
    it("resolves only the await bound to the exact current relationship request", async () => {
      const context = (requestId: string) => ({
        currentSession: { friendId: "sibling", channel: "telegram", key: "telegram:777:888", sessionPath: "/tmp/session.json" },
        relationshipAuthorization: { requestId, authorizedContextScopes: ["own_requests"], advertisedToolNames: ["resolve_await"], authorizeTool: vi.fn() },
      })
      const mine = context("request-mine")
      const other = context("request-other")
      await fileAwaitDef.handler({ name: "mine", condition: "ready", cadence: "5m" }, mine as any)

      expect(parse(await resolveAwaitDef.handler({ name: "mine", verdict: "yes", observation: "ready" }, other as any) as string).error).toMatch(/current relationship request/u)
      expect(parse(await resolveAwaitDef.handler({ name: "mine", verdict: "yes", observation: "ready" }, mine as any) as string)).toMatchObject({ verdict: "yes", archived: expect.stringContaining("mine.md") })
      expect(mockDeliverAwaitAlert).toHaveBeenCalledWith(expect.objectContaining({
        awaitFile: expect.objectContaining({ filed_for_friend_id: "sibling", filed_from: "telegram", filed_from_key: "telegram:777:888", request_id: "request-mine" }),
      }))
    })

    it("lets a tick resolve and cancel the await it is ticking even though the pipeline rewrote currentSession to the private-runtime session", async () => {
      const filing = {
        currentSession: { friendId: "peer", channel: "a2a", key: "conv-1", sessionPath: "/tmp/session.json" },
        relationshipAuthorization: { requestId: "request-tick", authorizedContextScopes: ["own_requests"], advertisedToolNames: ["resolve_await"], authorizeTool: vi.fn() },
      }
      await fileAwaitDef.handler({ name: "ticked", condition: "ready", cadence: "5m" }, filing as any)
      await fileAwaitDef.handler({ name: "bystander", condition: "ready", cadence: "5m" }, { ...filing, relationshipAuthorization: { ...filing.relationshipAuthorization, requestId: "request-bystander" } } as any)
      const tick = (awaitName: string, requestId: string | null) => ({
        currentSession: { friendId: "self", channel: "inner", key: "dialog", sessionPath: "/tmp/inner.json" },
        awaitTick: { awaitName, friendId: "peer", channel: "a2a", key: "conv-1", requestId },
        relationshipAuthorization: filing.relationshipAuthorization,
      })

      // The tick covers exactly its own await: an unrelated pending await in the same turn is still refused.
      expect(parse(await resolveAwaitDef.handler({ name: "bystander", verdict: "yes", observation: "x" }, tick("ticked", "request-tick") as any) as string).error).toMatch(/current relationship request/u)
      expect(parse(await cancelAwaitDef.handler({ name: "bystander" }, tick("ticked", "request-tick") as any) as string).code).toBe("not-yours")
      expect(fs.existsSync(path.join(agentRoot, "awaiting", "bystander.md"))).toBe(true)
      // A tick whose request does not match the await's filed request is refused too.
      expect(parse(await resolveAwaitDef.handler({ name: "ticked", verdict: "yes", observation: "x" }, tick("ticked", "request-other") as any) as string).error).toMatch(/current relationship request/u)

      expect(parse(await resolveAwaitDef.handler({ name: "ticked", verdict: "no", observation: "still downloading" }, tick("ticked", "request-tick") as any) as string)).toMatchObject({ verdict: "no", recorded: true })
      expect(parse(await cancelAwaitDef.handler({ name: "ticked" }, tick("ticked", "request-tick") as any) as string).canceled).toBe("ticked")
    })

    describe("plain peer awaits", () => {
      const filing = { currentSession: { friendId: "peer", channel: "a2a", key: "conv-1", sessionPath: "/tmp/session.json" }, relationshipAuthorization: { authorizedContextScopes: [], advertisedToolNames: ["await_condition"], authorizeTool: vi.fn() } }
      const tick = (awaitName = "plain", overrides: Record<string, unknown> = {}) => ({
        currentSession: { friendId: "self", channel: "inner", key: "dialog", sessionPath: "/tmp/inner.json" },
        awaitTick: { awaitName, friendId: "peer", channel: "a2a", key: "conv-1", requestId: null, ...overrides },
        relationshipAuthorization: filing.relationshipAuthorization,
      })
      const file = async (extra: Record<string, unknown> = {}) => {
        await fileAwaitDef.handler({ name: "plain", condition: "ready", cadence: "5m", ...extra }, filing as any)
        return fs.readFileSync(path.join(agentRoot, "awaiting", "plain.md"), "utf8")
      }

      it("files with the peer and conversation as provenance, no request id and no obligation", async () => {
        const text = await file()
        expect(text).toMatch(/filed_from: a2a/u)
        expect(text).toMatch(/filed_for_friend_id: peer/u)
        expect(text).toMatch(/filed_from_key: conv-1/u)
        expect(text).not.toMatch(/obligation_id/u)
        expect(readVerifiedPendingObligations(agentRoot)).toEqual([])
      })

      it("lets the peer's own tick record a no and resolve with a yes, delivering through the await alert", async () => {
        await file()
        expect(parse(await resolveAwaitDef.handler({ name: "plain", verdict: "no", observation: "not yet" }, tick() as any) as string)).toMatchObject({ verdict: "no", recorded: true })
        expect(parse(await resolveAwaitDef.handler({ name: "plain", verdict: "yes", observation: "it landed" }, tick() as any) as string)).toMatchObject({ verdict: "yes", archived: expect.stringContaining("plain.md") })
        expect(mockDeliverAwaitAlert).toHaveBeenCalledWith(expect.objectContaining({ awaitFile: expect.objectContaining({ filed_for_friend_id: "peer", filed_from: "a2a", request_id: null }) }))
      })

      it("refuses a chat turn, another peer's tick and an unrelated await, but lets its own tick cancel it", async () => {
        await file()
        await fileAwaitDef.handler({ name: "other", condition: "ready", cadence: "5m" }, filing as any)
        const chat = { ...filing, relationshipAuthorization: { ...filing.relationshipAuthorization } }
        expect(parse(await resolveAwaitDef.handler({ name: "plain", verdict: "yes", observation: "x" }, chat as any) as string).error).toMatch(/current relationship request/u)
        expect(parse(await resolveAwaitDef.handler({ name: "other", verdict: "yes", observation: "x" }, tick() as any) as string).error).toMatch(/current relationship request/u)
        expect(fs.existsSync(path.join(agentRoot, "awaiting", "plain.md"))).toBe(true)
        expect(fs.existsSync(path.join(agentRoot, "awaiting", "other.md"))).toBe(true)
        expect(parse(await cancelAwaitDef.handler({ name: "plain" }, tick() as any) as string).canceled).toBe("plain")
      })

      it("ends an await whose conversation no longer matches, and one that outlived its max age", async () => {
        await file()
        const result = parse(await resolveAwaitDef.handler({ name: "plain", verdict: "yes", observation: "x" }, tick("plain", { friendId: "intruder" }) as any) as string)
        expect(result.error).toMatch(/current relationship request/u)
        await file({ name: "aged", max_age: "1m" })
        const aged = path.join(agentRoot, "awaiting", "aged.md")
        fs.writeFileSync(aged, fs.readFileSync(aged, "utf8").replace(/created_at: .*/u, "created_at: 2020-01-01T00:00:00.000Z"))
        const expired = parse(await resolveAwaitDef.handler({ name: "aged", verdict: "yes", observation: "x" }, tick("aged") as any) as string)
        expect(expired.error).toMatch(/expired/u)
      })

      it("inspects a plain await directly", () => {
        expect(() => inspectPeerAwait(agentRoot, { friendId: "peer", key: "conv-1", awaitName: "nope" })).toThrow(/could not be verified/u)
      })
    })

    it("refuses a tick that carries no request for a request-bound await", async () => {
      await fileAwaitDef.handler({ name: "no_request", condition: "ready", cadence: "5m" }, {
        currentSession: { friendId: "peer", channel: "a2a", key: "conv-1", sessionPath: "/tmp/session.json" },
        relationshipAuthorization: { requestId: "request-nr", authorizedContextScopes: [], advertisedToolNames: ["resolve_await"], authorizeTool: vi.fn() },
      } as any)
      const ctx = {
        awaitTick: { awaitName: "no_request", friendId: "peer", channel: "a2a", key: "conv-1", requestId: null },
        relationshipAuthorization: { authorizedContextScopes: [], advertisedToolNames: ["resolve_await"], authorizeTool: vi.fn() },
      }
      expect(parse(await resolveAwaitDef.handler({ name: "no_request", verdict: "no", observation: "x" }, ctx as any) as string).error).toMatch(/current relationship request/u)
    })

    it("terminally cancels an await whose exact request obligation became stale before dispatch", async () => {
      const ctx = {
        currentSession: { friendId: "sibling", channel: "telegram", key: "telegram:777:888", sessionPath: "/tmp/session.json" },
        relationshipAuthorization: { requestId: "request-stale", authorizedContextScopes: ["own_requests"], advertisedToolNames: ["resolve_await"], authorizeTool: vi.fn() },
      }
      await fileAwaitDef.handler({ name: "stale", condition: "ready", cadence: "5m" }, ctx as any)
      const [obligation] = readVerifiedPendingObligations(agentRoot)
      advanceObligation(agentRoot, obligation!.id, { status: "fulfilled" })

      const result = parse(await resolveAwaitDef.handler({ name: "stale", verdict: "yes", observation: "ready" }, ctx as any) as string)

      expect(result.error).toMatch(/no longer active/u)
      expect(fs.existsSync(path.join(agentRoot, "awaiting", "stale.md"))).toBe(false)
      expect(readDoneFile(agentRoot, "stale")).toContain("status: canceled")
      expect(readDoneFile(agentRoot, "stale")).toContain("cancel_reason: request obligation is no longer active")
    })

    it("ends an await visibly when its obligation binding no longer matches", async () => {
      const ctx = {
        currentSession: { friendId: "sibling", channel: "telegram", key: "telegram:777:888", sessionPath: "/tmp/session.json" },
        relationshipAuthorization: { requestId: "request-moved", authorizedContextScopes: ["own_requests"], advertisedToolNames: ["resolve_await"], authorizeTool: vi.fn() },
      }
      await fileAwaitDef.handler({ name: "moved", condition: "ready", cadence: "5m" }, ctx as any)
      const [obligation] = readVerifiedPendingObligations(agentRoot)
      advanceObligation(agentRoot, obligation!.id, { currentArtifact: "awaiting/other.md" })

      const result = parse(await resolveAwaitDef.handler({ name: "moved", verdict: "yes", observation: "ready" }, ctx as any) as string)

      expect(result.error).toMatch(/binding no longer matches/u)
      expect(readDoneFile(agentRoot, "moved")).toContain("status: canceled")
      expect(mockEmitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({ event: "senses.relationship_await_failed", level: "error" }))
      const pendingDir = (await import("../../mind/pending")).getPrivateRuntimePendingDir("slugger")
      expect(fs.readdirSync(pendingDir).map((file) => JSON.parse(fs.readFileSync(path.join(pendingDir, file), "utf8")).content).join("\n")).toContain('my await "moved" was canceled')
    })

    it("preserves an await when its exact obligation record exists but cannot be verified", async () => {
      const ctx = {
        currentSession: { friendId: "sibling", channel: "telegram", key: "telegram:777:888", sessionPath: "/tmp/session.json" },
        relationshipAuthorization: { requestId: "request-corrupt", authorizedContextScopes: ["own_requests"], advertisedToolNames: ["resolve_await"], authorizeTool: vi.fn() },
      }
      await fileAwaitDef.handler({ name: "corrupt", condition: "ready", cadence: "5m" }, ctx as any)
      const [obligation] = readVerifiedPendingObligations(agentRoot)
      fs.writeFileSync(path.join(agentRoot, "arc", "obligations", `${obligation!.id}.json`), "{not-json", "utf8")

      await expect(resolveAwaitDef.handler({ name: "corrupt", verdict: "yes", observation: "ready" }, ctx as any)).rejects.toThrow(/could not be verified/u)
      expect(fs.existsSync(path.join(agentRoot, "awaiting", "corrupt.md"))).toBe(true)
      expect(fs.existsSync(path.join(agentRoot, "awaiting", ".done", "corrupt.md"))).toBe(false)
    })
  })

  describe("delivery deps injection", () => {
    beforeEach(() => {
      fs.mkdirSync(path.join(agentRoot, "friends"), { recursive: true })
      fs.writeFileSync(path.join(agentRoot, "friends", "ari.json"), JSON.stringify({ id: "ari", trustLevel: "family" }))
    })

    it("resetAwaitToolDeps clears injection and uses default writer", async () => {
      resetAwaitToolDeps()
      // file an await
      await fileAwaitDef.handler(
        { name: "hey_export", condition: "c", cadence: "5m", alert: "bluebubbles" },
        { currentSession: { friendId: "ari", channel: "bluebubbles", key: "x", sessionPath: "" } } as any,
      )
      // mock identity for default deps
      const { getPrivateRuntimePendingDir } = await import("../../mind/pending")
      const pendingDir = getPrivateRuntimePendingDir("slugger")
      cleanup.push(path.dirname(path.dirname(pendingDir))) // catch parent dirs

      // make alert path go through buildAwaitDeliveryDeps -> default
      mockDeliverAwaitAlert.mockImplementationOnce(async ({ deliveryDeps }) => {
        // exercise queuePending to ensure default writer works
        deliveryDeps.queuePending({
          from: "slugger",
          friendId: "ari",
          channel: "bluebubbles",
          key: "x",
          content: "msg",
          timestamp: 123,
        })
        return { attempted: true, delivery: { status: "queued_for_later", detail: "queued" } }
      })

      const result = parse(await resolveAwaitDef.handler(
        { name: "hey_export", verdict: "yes", observation: "ok" },
        undefined,
      ) as string)
      expect(result.verdict).toBe("yes")
      // a pending envelope was queued
      const files = fs.existsSync(pendingDir) ? fs.readdirSync(pendingDir) : []
      expect(files.length).toBeGreaterThan(0)
    })

    it("hands a guest's alert to the guest, not to my private folder", async () => {
      resetAwaitToolDeps()
      const friend = path.join(agentRoot, "friends", "maya.json")
      fs.mkdirSync(path.dirname(friend), { recursive: true })
      fs.writeFileSync(friend, JSON.stringify({ id: "maya", name: "Maya", trustLevel: "friend" }))
      const surfaceTool = await import("../../repertoire/tools-surface")
      const route = vi.spyOn(surfaceTool, "routeSurfaceToFriend").mockResolvedValue({ status: "queued" })
      const { getPendingDir, getPrivateRuntimePendingDir } = await import("../../mind/pending")
      const theirs = getPendingDir("slugger", "maya", "bluebubbles", "x")
      const kept = () => fs.existsSync(theirs) ? fs.readdirSync(theirs) : []
      const pendingDir = getPrivateRuntimePendingDir("slugger")
      const before = fs.existsSync(pendingDir) ? fs.readdirSync(pendingDir).length : 0
      await fileAwaitDef.handler({ name: "tide", condition: "c", cadence: "5m" }, { currentSession: { friendId: "maya", channel: "bluebubbles", key: "x", sessionPath: "" } } as any)
      mockDeliverAwaitAlert.mockImplementationOnce(async ({ deliveryDeps }) => {
        deliveryDeps.queuePending({ from: "slugger", friendId: "maya", channel: "bluebubbles", key: "x", content: "high tide", timestamp: 123 })
        return { attempted: true, delivery: { status: "queued_for_later", detail: "queued" } }
      })
      await resolveAwaitDef.handler({ name: "tide", verdict: "yes", observation: "ok" }, undefined)
      await vi.waitFor(() => expect(route).toHaveBeenCalledWith("slugger", "maya", "high tide", undefined))
      await vi.waitFor(() => expect(kept()).toEqual([]))
      expect(fs.existsSync(pendingDir) ? fs.readdirSync(pendingDir).length : 0).toBe(before)
    })

    it("keeps a guest's alert in the chat they asked in when it can't be sent, and leaves a request-bound one to its next check", async () => {
      resetAwaitToolDeps()
      const friend = path.join(agentRoot, "friends", "maya.json")
      fs.mkdirSync(path.dirname(friend), { recursive: true })
      fs.writeFileSync(friend, JSON.stringify({ id: "maya", name: "Maya", trustLevel: "friend" }))
      const surfaceTool = await import("../../repertoire/tools-surface")
      const route = vi.spyOn(surfaceTool, "routeSurfaceToFriend")
      const { getPendingDir } = await import("../../mind/pending")
      const theirs = getPendingDir("slugger", "maya", "teams", "c1")
      cleanup.push(theirs)
      const alert = async (name: string, extra: object) => {
        await fileAwaitDef.handler({ name, condition: "c", cadence: "5m" }, { currentSession: { friendId: "maya", channel: "teams", key: "c1", sessionPath: "" } } as any)
        mockDeliverAwaitAlert.mockImplementationOnce(async ({ deliveryDeps }) => {
          deliveryDeps.queuePending({ from: "slugger", friendId: "maya", channel: "teams", key: "c1", content: name, timestamp: Date.now(), ...extra })
          return { attempted: true, delivery: { status: "queued_for_later", detail: "queued" } }
        })
        await resolveAwaitDef.handler({ name, verdict: "yes", observation: "ok" }, undefined)
      }
      route.mockClear().mockResolvedValueOnce({ status: "failed" }).mockRejectedValueOnce(new Error("offline"))
      await alert("refused", {})
      await alert("offline", {})
      await alert("bound", { requestId: "r1" })
      await vi.waitFor(() => expect(route).toHaveBeenCalledTimes(2))
      expect(route).toHaveBeenCalledWith("slugger", "maya", "refused", { channel: "teams", key: "c1" })
      await new Promise((resolve) => setTimeout(resolve, 20))
      expect(fs.readdirSync(theirs).map((file) => JSON.parse(fs.readFileSync(path.join(theirs, file), "utf8")).content).sort()).toEqual(["offline", "refused"])
    })

    it("files an await from a live call for the caller, who has no session", async () => {
      await fileAwaitDef.handler({ name: "ferry", condition: "c", cadence: "5m" }, { context: { friend: { id: "maya" }, channel: { channel: "voice" } } } as any)
      const file = fs.readFileSync(path.join(agentRoot, "awaiting", "ferry.md"), "utf8")
      expect(file).toContain("filed_for_friend_id: maya")
      expect(file).toContain("filed_from: voice")
    })

    it("default writer caps oversized pending message content before queueing", async () => {
      resetAwaitToolDeps()
      await fileAwaitDef.handler(
        { name: "hey_export", condition: "c", cadence: "5m", alert: "bluebubbles" },
        { currentSession: { friendId: "ari", channel: "bluebubbles", key: "x", sessionPath: "" } } as any,
      )
      const { getPrivateRuntimePendingDir } = await import("../../mind/pending")
      const pendingDir = getPrivateRuntimePendingDir("slugger")
      cleanup.push(path.dirname(path.dirname(pendingDir)))
      const oversized = makeOversizedAgentContent("await fallback pending ")

      mockDeliverAwaitAlert.mockImplementationOnce(async ({ deliveryDeps }) => {
        deliveryDeps.queuePending({
          from: "slugger",
          friendId: "ari",
          channel: "bluebubbles",
          key: "x",
          content: oversized,
          timestamp: 123,
        })
        return { attempted: true, delivery: { status: "queued_for_later", detail: "queued" } }
      })

      await resolveAwaitDef.handler(
        { name: "hey_export", verdict: "yes", observation: "ok" },
        undefined,
      )

      const [queuedFile] = fs.readdirSync(pendingDir)
      const queued = JSON.parse(fs.readFileSync(path.join(pendingDir, queuedFile), "utf-8")) as { content: string }
      const expected = expectedCappedContent(oversized)
      const marker = expectedTruncationMarker(oversized)
      expect({
        equalsExpected: queued.content === expected,
        includesMarker: queued.content.includes(marker),
      }).toEqual({ equalsExpected: true, includesMarker: true })
    })

    it("adds the A2A owner deliverer to the delivery deps without displacing injected deliverers", async () => {
      const telegram = vi.fn()
      setAwaitToolDeps({ buildDeliveryDeps: () => ({ agentName: "slugger", queuePending: vi.fn(), deliverers: { telegram } }) })
      await fileAwaitDef.handler(
        { name: "a2a_wait", condition: "c", cadence: "5m" },
        { currentSession: { friendId: "peer", channel: "a2a", key: "conv-1", sessionPath: "" }, relationshipAuthorization: { requestId: "req-1", authorizedContextScopes: [], advertisedToolNames: ["await_condition"], authorizeTool: vi.fn() } } as any,
      )
      mockDeliverAwaitAlert.mockImplementationOnce(async ({ deliveryDeps }) => {
        expect(deliveryDeps.deliverers.telegram).toBe(telegram)
        expect(deliveryDeps.deliverers.a2a).toEqual(expect.any(Function))
        return { attempted: true, delivery: { status: "queued_for_later", detail: "ok" } }
      })
      await resolveAwaitDef.handler({ name: "a2a_wait", verdict: "yes", observation: "ok" }, undefined)
      expect(mockDeliverAwaitAlert).toHaveBeenCalledTimes(1)
    })

    it("setAwaitToolDeps overrides delivery deps factory", async () => {
      const customQueue = vi.fn()
      setAwaitToolDeps({
        buildDeliveryDeps: () => ({ agentName: "custom-agent", queuePending: customQueue }),
      })

      await fileAwaitDef.handler(
        { name: "hey_export", condition: "c", cadence: "5m", alert: "bluebubbles" },
        { currentSession: { friendId: "ari", channel: "bluebubbles", key: "x", sessionPath: "" } } as any,
      )

      mockDeliverAwaitAlert.mockImplementationOnce(async ({ deliveryDeps }) => {
        expect(deliveryDeps.agentName).toBe("custom-agent")
        deliveryDeps.queuePending({ from: "x", friendId: "ari", channel: "bluebubbles", key: "x", content: "y", timestamp: 1 })
        return { attempted: true, delivery: { status: "queued_for_later", detail: "ok" } }
      })

      await resolveAwaitDef.handler({ name: "hey_export", verdict: "yes", observation: "ok" }, undefined)
      expect(customQueue).toHaveBeenCalled()
    })
  })

  describe("relationship follow-up verification", () => {
    const route = { friendId: "sibling", channel: "telegram", key: "telegram:777:888" }
    const context = (requestId: string) => ({
      currentSession: { ...route, sessionPath: "/tmp/session.json" },
      relationshipAuthorization: { requestId, authorizedContextScopes: ["own_requests"], advertisedToolNames: ["await_condition", "resolve_await", "cancel_await"], authorizeTool: vi.fn() },
    })

    it("distinguishes missing, unbound, expired, and exact active follow-up authority", async () => {
      expect(() => inspectRelationshipFollowUp(agentRoot, { ...route, requestId: "request", awaitName: "missing" })).toThrow(/could not be verified/u)

      await fileAwaitDef.handler({ name: "unbound", condition: "c", cadence: "5m" }, undefined)
      expect(inspectRelationshipFollowUp(agentRoot, { ...route, requestId: "request", awaitName: "unbound" })).toEqual({ active: false, reason: "request obligation is missing" })

      const ctx = context("request-expiry")
      await fileAwaitDef.handler({ name: "expires", condition: "c", cadence: "5m", max_age: "1m" }, ctx as any)
      expect(inspectRelationshipFollowUp(agentRoot, { ...route, requestId: "request-expiry", awaitName: "expires", now: Date.now() + 120_000 })).toEqual({ active: false, reason: "request obligation await expired" })
      expect(inspectRelationshipFollowUp(agentRoot, { ...route, requestId: "request-expiry", awaitName: "expires", allowElapsed: true, now: Date.now() + 120_000 })).toEqual({ active: true })

      const missingObligation = context("request-obligation-missing")
      await fileAwaitDef.handler({ name: "obligation_missing", condition: "c", cadence: "5m" }, missingObligation as any)
      const pending = readVerifiedPendingObligations(agentRoot).find((candidate) => candidate.requestId === "request-obligation-missing")!
      fs.unlinkSync(path.join(agentRoot, "arc", "obligations", `${pending.id}.json`))
      expect(inspectRelationshipFollowUp(agentRoot, { ...route, requestId: "request-obligation-missing", awaitName: "obligation_missing" })).toEqual({ active: false, reason: "request obligation is missing" })

      const missingCreatedAt = context("request-created-at")
      await fileAwaitDef.handler({ name: "created_at_missing", condition: "c", cadence: "5m", max_age: "1m" }, missingCreatedAt as any)
      const awaitPath = path.join(agentRoot, "awaiting", "created_at_missing.md")
      fs.writeFileSync(awaitPath, fs.readFileSync(awaitPath, "utf8").replace(/^created_at:.*\n/mu, ""), "utf8")
      expect(inspectRelationshipFollowUp(agentRoot, { ...route, requestId: "request-created-at", awaitName: "created_at_missing", now: Date.now() + 120_000 })).toEqual({ active: true })

      const implicitNow = context("request-implicit-now")
      await fileAwaitDef.handler({ name: "implicit_now", condition: "c", cadence: "5m", max_age: "1m" }, implicitNow as any)
      const implicitPath = path.join(agentRoot, "awaiting", "implicit_now.md")
      fs.writeFileSync(implicitPath, fs.readFileSync(implicitPath, "utf8").replace(/^created_at:.*$/mu, "created_at: 2000-01-01T00:00:00.000Z"), "utf8")
      expect(inspectRelationshipFollowUp(agentRoot, { ...route, requestId: "request-implicit-now", awaitName: "implicit_now" })).toEqual({ active: false, reason: "request obligation await expired" })
    })

    it("scans pending obligations without a supplied await name and respects elapsed policy", async () => {
      const ctx = context("request-scan")
      await fileAwaitDef.handler({ name: "scan", condition: "c", cadence: "5m", max_age: "1m" }, ctx as any)
      expect(hasActiveRelationshipFollowUp(agentRoot, { ...route, requestId: "request-scan", now: Date.now() + 120_000 })).toBe(false)
      expect(hasActiveRelationshipFollowUp(agentRoot, { ...route, requestId: "request-scan", allowElapsed: true, now: Date.now() + 120_000 })).toBe(true)
      expect(hasActiveRelationshipFollowUp(agentRoot, { ...route, requestId: "other" })).toBe(false)

      const noExpiry = context("request-no-expiry")
      await fileAwaitDef.handler({ name: "no_expiry", condition: "c", cadence: "5m" }, noExpiry as any)
      expect(hasActiveRelationshipFollowUp(agentRoot, { ...route, requestId: "request-no-expiry", now: Date.now() + 120_000 })).toBe(true)

      const implicitNow = context("request-scan-implicit-now")
      await fileAwaitDef.handler({ name: "scan_implicit_now", condition: "c", cadence: "5m", max_age: "1m" }, implicitNow as any)
      const implicitPath = path.join(agentRoot, "awaiting", "scan_implicit_now.md")
      fs.writeFileSync(implicitPath, fs.readFileSync(implicitPath, "utf8").replace(/^created_at:.*$/mu, "created_at: 2000-01-01T00:00:00.000Z"), "utf8")
      expect(hasActiveRelationshipFollowUp(agentRoot, { ...route, requestId: "request-scan-implicit-now" })).toBe(false)
    })

    it("rejects stale-await cancellation when the named await cannot be archived", () => {
      expect(() => cancelStaleAwait(agentRoot, "slugger", "missing", "stale")).toThrow(/could not be archived/u)
    })

    it("reports the requested await when an adversarial name changes its serialized identity", async () => {
      await fileAwaitDef.handler({ name: "identity_shift", condition: "c", cadence: "5m" }, undefined)
      const shiftingName = { toString: () => "identity_shift", toJSON: () => "different" }
      expect(() => cancelStaleAwait(agentRoot, "slugger", shiftingName as unknown as string, "stale")).toThrow(/identity_shift/u)
    })

    it("contains external-event authority to the event root and reports a missing exact record", () => {
      const eventRoot = path.join(agentRoot, "external-events")
      expect(() => inspectExternalEventAwait("slugger", { recordPath: path.join(agentRoot, "outside.json"), awaitName: "wait", wakeAt: "2099-01-01T00:00:00.000Z" }, eventRoot)).toThrow(/outside the event root/u)
      expect(inspectExternalEventAwait("slugger", { recordPath: path.join(eventRoot, "missing.json"), awaitName: "wait", wakeAt: "2099-01-01T00:00:00.000Z" }, eventRoot)).toEqual({ active: false, reason: "external event disposition is missing" })
    })

    it("rejects event and relationship tool calls without an exact binding", async () => {
      const event = { schemaVersion: 1, recordPath: path.join(agentRoot, "external-events", "missing.json"), agent: "slugger", source: "guard", eventId: "evt", generation: 1, observationRevision: "rev", claimOwner: "worker" }
      expect(parse(await fileAwaitDef.handler({ name: "no_owner", condition: "c", cadence: "5m" }, { currentExternalEvent: event } as any) as string).error).toMatch(/owner relationship/u)

      const authorization = { requestId: "request", authorizedContextScopes: [], advertisedToolNames: [], authorizeTool: vi.fn() }
      expect(parse(await resolveAwaitDef.handler({ name: "missing", verdict: "yes", observation: "x" }, { relationshipAuthorization: authorization } as any) as string).error).toMatch(/limited/u)
      expect(parse(await resolveAwaitDef.handler({ verdict: "yes", observation: "x" }, { relationshipAuthorization: authorization } as any) as string).error).toMatch(/limited/u)
      expect(parse(await cancelAwaitDef.handler({ name: "missing" }, { relationshipAuthorization: authorization } as any) as string).code).toBe("await-not-found")
      expect(parse(await resolveAwaitDef.handler({ name: "missing", verdict: "yes", observation: "x" }, { currentSession: { ...route, sessionPath: "" }, relationshipAuthorization: { ...authorization, requestId: undefined } } as any) as string).error).toMatch(/limited/u)
    })

    it("rejects an external-event await whose exact disposition is already stale", async () => {
      const previousHome = process.env.HOME
      process.env.HOME = agentRoot
      try {
        const event = recordExternalEvent({ agent: "slugger", source: "guard", eventType: "health.observed", eventId: "stale", observationRevision: "rev-1" }, { root: getExternalEventRoot() })
        const claim = claimExternalEvent(event.recordPath, { owner: "worker", expectedVersion: event.version, expectedGeneration: event.generation })
        commitExternalEventDisposition(event.recordPath, {
          owner: "worker", expectedVersion: claim.version, expectedGeneration: claim.generation,
          disposition: { classifiedRevision: "rev-1", classification: "snoozed", stewardPolicy: { kind: "none" }, decision: "silent", reason: "later", nextWake: { kind: "at", at: "2099-01-01T00:00:00.000Z" }, careId: null, awaitId: "different_wait", actionRefs: [], verificationRefs: [] },
        })
        await fileAwaitDef.handler({ name: "stale_event_wait", condition: "c", cadence: "5m", wake_at: "2099-01-01T00:00:00.000Z" }, { context: { friend: { id: "owner" } }, currentExternalEvent: claim } as any)
        await expect(resolveAwaitDef.handler({ name: "stale_event_wait", verdict: "yes", observation: "ready" }, undefined)).rejects.toThrow(/authority changed/u)
      } finally {
        if (previousHome === undefined) delete process.env.HOME
        else process.env.HOME = previousHome
      }
    })

    it("rejects malformed or missing await artifacts and fulfills orphaned revocation obligations", () => {
      const route = { friendId: "sibling", channel: "telegram", key: "telegram:777:888" }
      createObligation(agentRoot, { origin: route, owedTo: route, requestId: "request-unbound", content: "c" })
      const malformed = createObligation(agentRoot, { origin: route, owedTo: route, requestId: "request-malformed", content: "c" })
      advanceObligation(agentRoot, malformed.id, { currentSurface: { kind: "session", label: "telegram" }, currentArtifact: "awaiting/.md", nextAction: "c" })
      expect(hasActiveRelationshipFollowUp(agentRoot, { ...route, requestId: "request-malformed" })).toBe(false)

      const missing = createObligation(agentRoot, { origin: route, owedTo: route, requestId: "request-missing", content: "c" })
      advanceObligation(agentRoot, missing.id, { currentSurface: { kind: "session", label: "telegram" }, currentArtifact: "awaiting/missing.md", nextAction: "c" })
      expect(hasActiveRelationshipFollowUp(agentRoot, { ...route, requestId: "request-missing" })).toBe(false)

      cancelRelationshipFollowUps(agentRoot, "slugger", route)
      expect(readVerifiedPendingObligations(agentRoot)).toEqual([])
    })

    it("cancels an exact live request await when the relationship is revoked", async () => {
      const route = { friendId: "sibling", channel: "telegram", key: "telegram:777:888" }
      await fileAwaitDef.handler({ name: "revoked_request", condition: "c", cadence: "5m" }, {
        currentSession: { ...route, sessionPath: "/tmp/session.json" },
        relationshipAuthorization: { requestId: "request-revoked", authorizedContextScopes: ["own_requests"], advertisedToolNames: ["await_condition"], authorizeTool: vi.fn() },
      } as any)

      cancelRelationshipFollowUps(agentRoot, "slugger", route)

      expect(fs.existsSync(path.join(agentRoot, "awaiting", "revoked_request.md"))).toBe(false)
      expect(readDoneFile(agentRoot, "revoked_request")).toContain("cancel_reason: relationship revoked")
      expect(readVerifiedPendingObligations(agentRoot)).toEqual([])
    })
  })

  describe("tool registration shape", () => {
    it("exposes three tools with the expected names and required params", () => {
      const names = awaitingToolDefinitions.map((d) => d.tool.function.name).sort()
      expect(names).toEqual(["await_condition", "cancel_await", "resolve_await"])
    })
  })
})
