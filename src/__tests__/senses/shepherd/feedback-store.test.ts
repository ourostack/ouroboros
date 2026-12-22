import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { createHash, randomUUID } from "node:crypto"
import { afterEach, describe, expect, it, vi } from "vitest"
import Database from "better-sqlite3"
import {
  feedbackStorePath, openFeedbackStore, readFeedbackSnapshot, reconcileShepherdFeedback,
  type FeedbackInput, type FeedbackReconciliationRequest, type FeedbackStore,
} from "../../../senses/shepherd/feedback-store"

vi.mock("node:fs", async original => {
  const actual = await original<typeof import("node:fs")>()
  return { ...actual, openSync: vi.fn(actual.openSync), readFileSync: vi.fn(actual.readFileSync) }
})

const stores: FeedbackStore[] = []
afterEach(() => { for (const store of stores.splice(0)) store.close(); vi.restoreAllMocks() })

function open(file = path.join(fs.mkdtempSync(path.join(os.tmpdir(), "shepherd-feedback-")), "feedback", "queue.sqlite")) {
  const store = openFeedbackStore(file)
  stores.push(store)
  return { store, file }
}

function input(overrides: Partial<FeedbackInput> = {}): FeedbackInput {
  return {
    id: `feedback:${randomUUID()}`, actorId: "owner", agent: "orchid-runtime",
    bodyHash: createHash("sha256").update("original feedback").digest("hex"),
    createdAt: "2026-10-15T19:00:00.000Z",
    source: { id: "11111111-1111-4111-8111-111111111111", host: "cmux", label: "Original terminal",
      tty: "/dev/ttys001", cwd: "/project", task: null },
    packet: { feedback: "You should have caught the premature stop.", context: null, screen: "Plan written. Want me to proceed?", previousReturn: null },
    recipient: { friendId: "owner", aadObjectId: "owner-aad", tenantId: "owner-tenant" },
    receipt: "Orchid One: received. I will follow up in Teams.",
    ...overrides,
  }
}

describe("durable session feedback custody", () => {
  it("preserves its immutable source and original receipt when an identical submission is retried", () => {
    const { store, file } = open()
    const original = input()
    const accepted = store.submit(original)
    const retried = store.submit({ ...original, source: { ...original.source, label: "Drifted", tty: "/dev/ttys999" }, receipt: "different" })
    expect(retried).toEqual(accepted)
    expect(store.read(original.id, "other-actor")).toBeNull()
    expect(fs.statSync(file).mode & 0o777).toBe(0o600)
    expect(fs.statSync(path.dirname(file)).mode & 0o777).toBe(0o700)
    store.close()
    const reopened = open(file).store
    expect(reopened.read(original.id, "owner")?.source.tty).toBe("/dev/ttys001")
    expect(reopened.pending().map(record => record.id)).toEqual([original.id])
  })

  it("rejects changed bodies and independently scopes the same request ID to different actors", () => {
    const { store } = open()
    const original = input()
    store.submit(original)
    expect(() => store.submit({ ...original, bodyHash: "a".repeat(64) })).toThrow("different")
    store.submit({ ...original, actorId: "second", recipient: { ...original.recipient, friendId: "second" } })
    expect(store.pending()).toHaveLength(2)
  })

  it("allows one review owner across independent database connections and never reclaims an uncertain invocation", () => {
    const { store, file } = open()
    const record = store.submit(input())
    const other = open(file).store
    expect(store.claimReview(record.id, record.actorId, "worker-a")?.review.state).toBe("claimed")
    expect(other.claimReview(record.id, record.actorId, "worker-b")).toBeNull()
    expect(other.pending()).toEqual([])
    expect(() => other.completeReview(record.id, record.actorId, "worker-b", "Wrong owner")).toThrow("owner")
    store.close()
    const reopened = open(file).store
    expect(reopened.read(record.id, record.actorId)?.review.state).toBe("claimed")
    expect(reopened.claimReview(record.id, record.actorId, "worker-c")).toBeNull()
  })

  it("persists the full response before one transport claim and binds clarification to actor, chat and real message", () => {
    const { store } = open()
    const record = store.submit(input())
    store.claimReview(record.id, "owner", "worker")
    store.completeReview(record.id, "owner", "worker", "I recorded a session-only correction. Did you mean this project too?")
    expect(store.claimDelivery(record.id, "owner", "sender")?.review.response).toContain("session-only")
    expect(store.claimDelivery(record.id, "owner", "other-sender")).toBeNull()
    expect(store.read(record.id, "owner")?.delivery.state).toBe("unknown")
    store.completeDelivery(record.id, "owner", "sender", { state: "sent", conversationId: "private-chat", messageId: "activity-1" })
    expect(store.findReply("owner", "private-chat", "activity-1")?.id).toBe(record.id)
    expect(store.findReply("other", "private-chat", "activity-1")).toBeNull()
    expect(store.findReply("owner", "other-chat", "activity-1")).toBeNull()
    expect(store.hasReply("activity-1")).toBe(true)
    expect(store.hasReply("ordinary-activity")).toBe(false)
    expect(store.pending()).toEqual([])
    expect(store.read(record.id, "owner")?.delivery.state).toBe("sent")
  })

  it("retries only definite not-sent outcomes, never a transport with unknown acceptance", () => {
    const { store } = open()
    const record = store.submit(input())
    store.claimReview(record.id, "owner", "worker")
    store.completeReview(record.id, "owner", "worker", "Acknowledged.")
    store.claimDelivery(record.id, "owner", "sender-a")
    store.completeDelivery(record.id, "owner", "sender-a", { state: "pending", reason: "definitely not sent" })
    expect(store.claimDelivery(record.id, "owner", "sender-b")?.delivery.attempts).toBe(2)
    store.completeDelivery(record.id, "owner", "sender-b", { state: "unknown", reason: "connection lost after send" })
    expect(store.claimDelivery(record.id, "owner", "sender-c")).toBeNull()
    expect(store.read(record.id, "owner")?.delivery.reason).toContain("connection lost")
  })

  it("reserves response capacity before acceptance and keeps an oversized later response from erasing custody", () => {
    const { store } = open()
    expect(() => store.submit(input({ packet: { feedback: "feedback", context: "x".repeat(40_000), screen: "x".repeat(20_000), previousReturn: null } }))).toThrow()
    const record = store.submit(input())
    store.claimReview(record.id, "owner", "worker")
    expect(() => store.completeReview(record.id, "owner", "worker", "x".repeat(20_000))).toThrow("response")
    expect(store.read(record.id, "owner")?.review.state).toBe("claimed")
  })

  it("does not make the hot queue cap a lifetime usage ceiling after accepted delivery", () => {
    const { store } = open()
    const first = store.submit(input())
    store.claimReview(first.id, "owner", "review")
    store.completeReview(first.id, "owner", "review", "Recorded.")
    store.claimDelivery(first.id, "owner", "send")
    store.completeDelivery(first.id, "owner", "send", { state: "sent", conversationId: "chat", messageId: "first" })
    for (let index = 0; index < 512; index++) store.submit(input())
    expect(() => store.submit(input())).toThrow("capacity")
    expect(store.read(first.id, "owner")?.delivery.messageId).toBe("first")
    expect(store.findReply("owner", "chat", "first")?.id).toBe(first.id)
    expect(store.hasReply("first")).toBe(true)
  }, 30_000)

  it("refuses database and archive symlinks instead of following another file", () => {
    const directory = fs.mkdtempSync(path.join(os.tmpdir(), "shepherd-feedback-links-"))
    const target = path.join(directory, "target")
    fs.writeFileSync(target, "preserve")
    const file = path.join(directory, "queue.sqlite")
    fs.symlinkSync(target, file)
    expect(() => openFeedbackStore(file)).toThrow()
    expect(fs.readFileSync(target, "utf8")).toBe("preserve")
  })

  it.each([
    { review: { state: "complete", owner: null, response: null, reason: null } },
    { review: { state: "claimed", owner: null, response: null, reason: null } },
    { delivery: { state: "sent", owner: null, attempts: 1, conversationId: null, messageId: null, reason: null } },
  ])("refuses corrupt phase evidence instead of advertising completion: %j", change => {
    const { store, file } = open()
    const record = store.submit(input())
    const database = new Database(file)
    try {
      database.prepare("UPDATE feedback SET data=? WHERE actor=? AND id=?")
        .run(JSON.stringify({ ...record, ...change }), record.actorId, record.id)
    } finally { database.close() }
    expect(() => store.read(record.id, record.actorId)).toThrow("schema")
  })

  it("rejects unsupported database generations instead of opening them as today's schema", () => {
    const { store, file } = open()
    store.close()
    const database = new Database(file)
    database.pragma("user_version = 99")
    database.close()
    expect(() => openFeedbackStore(file)).toThrow("schema")
  })

  it("rejects UUID-shaped garbage and malformed historical judgments rather than preserving them as verified context", () => {
    const { store } = open()
    expect(() => store.submit(input({ id: `feedback:${"-".repeat(36)}` }))).toThrow("schema")
    const original = input()
    expect(() => store.submit({ ...original, source: { ...original.source, id: "-".repeat(36) } })).toThrow("schema")
    const malformed: FeedbackInput = JSON.parse(JSON.stringify(original))
    Object.assign(malformed.packet, { previousReturn: {} })
    expect(() => store.submit(malformed)).toThrow("schema")
  })

  it("retains custody when a late sender/unknown request or malformed outcome tries to change it", () => {
    const { store } = open()
    const record = store.submit(input())
    expect(store.claimDelivery(record.id, record.actorId, "sender")).toBeNull()
    expect(() => store.claimReview("unknown", "owner", "worker")).toThrow("unknown")
    expect(() => store.claimReview(record.id, "owner", "")).toThrow("owner")
    store.claimReview(record.id, "owner", "worker")
    expect(() => store.completeReview(record.id, "owner", "worker", "answer", "")).toThrow("uncertainty")
    store.completeReview(record.id, "owner", "worker", "answer")
    store.claimDelivery(record.id, "owner", "sender")
    expect(() => store.completeDelivery(record.id, "owner", "other", { state: "pending" })).toThrow("owner")
    expect(() => store.completeDelivery(record.id, "owner", "sender", { state: "sent" })).toThrow("receipt")
    const malformed = JSON.parse('{"state":"fabricated"}')
    expect(() => store.completeDelivery(record.id, "owner", "sender", malformed)).toThrow("state")
    expect(store.read(record.id, "owner")?.delivery.state).toBe("unknown")
  })

  it.each([
    { actorId: "x".repeat(513) },
    { agent: "x".repeat(257) },
    { receipt: "x".repeat(4097) },
  ])("refuses oversized identity/receipt metadata before creating custody: %j", override => {
    const { store } = open()
    const value = input(override)
    if (override.actorId) value.recipient.friendId = override.actorId
    expect(() => store.submit(value)).toThrow("limit")
    expect(store.pending()).toEqual([])
  })

  it("reserves enough space for the later full response even when each source field fits its own bound", () => {
    const { store } = open()
    const value = input()
    value.packet.context = "x".repeat(7000)
    value.packet.screen = "x".repeat(14000)
    value.packet.previousReturn = {
      at: "now", host: "cmux", session: value.source.id, transition: "old", agent: "Copilot", cwd: "/project", task: null,
      kind: "done", action: "let_through", reason: "x".repeat(30000), reply: null, latencyMs: null, inputTokens: null,
    }
    expect(() => store.submit(value)).toThrow("reserved response capacity")
    expect(store.pending()).toEqual([])
  })

  it("refuses unsafe database locations, permissions and unsupported existing table layouts", () => {
    expect(() => openFeedbackStore("relative.sqlite")).toThrow("path")
    const { store, file } = open()
    store.close()
    fs.chmodSync(path.dirname(file), 0o755)
    expect(() => openFeedbackStore(file)).toThrow("directory")
    fs.chmodSync(path.dirname(file), 0o700)
    fs.chmodSync(file, 0o644)
    expect(() => openFeedbackStore(file)).toThrow("file")
    fs.chmodSync(file, 0o600)
    const directory = fs.mkdtempSync(path.join(os.tmpdir(), "malformed-feedback-db-"))
    const malformed = path.join(directory, "queue.sqlite")
    const database = new Database(malformed)
    database.exec("CREATE TABLE feedback (wrong TEXT)")
    database.pragma("user_version = 1")
    database.close()
    fs.chmodSync(malformed, 0o600)
    expect(() => openFeedbackStore(malformed)).toThrow()
  })

  it("refuses a changed process owner before trusting either directory or database bytes", () => {
    const { store, file } = open()
    store.close()
    const uid = process.getuid!()
    const owner = vi.spyOn(process, "getuid")
    try {
      owner.mockReturnValue(uid + 1)
      expect(() => openFeedbackStore(file)).toThrow("ownership")
      owner.mockReset().mockReturnValueOnce(uid).mockReturnValue(uid + 1)
      expect(() => openFeedbackStore(file)).toThrow("ownership")
    } finally { owner.mockRestore() }
  })

  it("reconciles an already-written identical archive without overwriting a conflicting one", () => {
    const { store, file } = open()
    const record = store.submit(input())
    store.claimReview(record.id, "owner", "worker")
    store.completeReview(record.id, "owner", "worker", "Recorded.")
    store.claimDelivery(record.id, "owner", "sender")
    const before = store.read(record.id, "owner")!
    const receipt = { state: "sent" as const, conversationId: "chat", messageId: "activity" }
    store.completeDelivery(record.id, "owner", "sender", receipt)
    const directory = path.join(path.dirname(file), "receipts")
    const archive = path.join(directory, fs.readdirSync(directory)[0]!)
    const database = new Database(file)
    try {
      database.prepare("UPDATE feedback SET data=?,archive_hash=NULL,conversation=NULL,message=NULL WHERE id=?")
        .run(JSON.stringify(before), record.id)
      store.completeDelivery(record.id, "owner", "sender", receipt)
      expect(store.read(record.id, "owner")?.delivery.state).toBe("sent")
      database.prepare("UPDATE feedback SET data=?,archive_hash=NULL,conversation=NULL,message=NULL WHERE id=?")
        .run(JSON.stringify(before), record.id)
      fs.writeFileSync(archive, "conflicting immutable bytes")
      expect(() => store.completeDelivery(record.id, "owner", "sender", receipt)).toThrow("archive conflict")
      expect(fs.readFileSync(archive, "utf8")).toBe("conflicting immutable bytes")
      expect(store.read(record.id, "owner")?.delivery.state).toBe("unknown")
    } finally { database.close() }
  })

  it("rejects oversized or changed archived receipt bytes instead of presenting a made-up acknowledgement", () => {
    const { store, file } = open()
    const record = store.submit(input())
    store.claimReview(record.id, "owner", "worker")
    store.completeReview(record.id, "owner", "worker", "Recorded.")
    store.claimDelivery(record.id, "owner", "sender")
    store.completeDelivery(record.id, "owner", "sender", { state: "sent", conversationId: "chat", messageId: "activity" })
    const directory = path.join(path.dirname(file), "receipts")
    const archive = path.join(directory, fs.readdirSync(directory)[0]!)
    const original = fs.readFileSync(archive, "utf8")
    fs.writeFileSync(archive, "x".repeat(70000))
    expect(() => store.read(record.id, "owner")).toThrow("byte limit")
    fs.writeFileSync(archive, original.replace("Recorded.", "Forged!!"))
    expect(() => store.read(record.id, "owner")).toThrow("fingerprint")
  })

  it.each([
    { label: "non-record", patch: null },
    { label: "mismatched recipient", patch: { actorId: "different-actor" } },
    { label: "missing review", patch: { review: null } },
    { label: "missing delivery", patch: { delivery: null } },
    { label: "invalid review phase", patch: { review: { state: "invented", owner: null, response: null, reason: null } } },
  ])("refuses corrupted stored $label data before exposing a receipt", ({ patch }) => {
    const { store, file } = open()
    const record = store.submit(input())
    const value = patch === null ? null : { ...record, ...patch }
    const database = new Database(file)
    try { database.prepare("UPDATE feedback SET data=?").run(JSON.stringify(value)) } finally { database.close() }
    expect(() => store.read(record.id, "owner")).toThrow("schema")
  })

  it("rejects oversized row bytes and valid-but-substituted row identities", () => {
    const { store, file } = open()
    const record = store.submit(input())
    const database = new Database(file)
    try {
      database.prepare("UPDATE feedback SET data=?").run("x".repeat(70000))
      expect(() => store.read(record.id, "owner")).toThrow("byte limit")
      database.prepare("UPDATE feedback SET data=?").run(JSON.stringify({ ...record, id: `feedback:${randomUUID()}` }))
      expect(() => store.read(record.id, "owner")).toThrow("identity")
    } finally { database.close() }
  })

  it("surfaces a failed database creation rather than creating an in-memory success substitute", async () => {
    const directory = fs.mkdtempSync(path.join(os.tmpdir(), "failed-feedback-store-"))
    const file = path.join(directory, "queue.sqlite")
    const nativeOpen = (await vi.importActual<typeof import("node:fs")>("node:fs")).openSync
    const hook = vi.spyOn(fs, "openSync").mockImplementation((target, flags, mode) => {
      if (target === file) throw Object.assign(new Error("storage unavailable"), { code: "EIO" })
      return nativeOpen(target, flags, mode)
    })
    try {
      expect(() => openFeedbackStore(file)).toThrow("storage unavailable")
      expect(fs.existsSync(file)).toBe(false)
    } finally { hook.mockRestore() }
  })

  it("retains uncertain delivery when receipt archival fails after transport acceptance", async () => {
    const { store, file } = open()
    const record = store.submit(input())
    store.claimReview(record.id, "owner", "worker")
    store.completeReview(record.id, "owner", "worker", "Recorded.")
    store.claimDelivery(record.id, "owner", "sender")
    const before = store.read(record.id, "owner")!
    const receipt = { state: "sent" as const, conversationId: "chat", messageId: "activity" }
    store.completeDelivery(record.id, "owner", "sender", receipt)
    const directory = path.join(path.dirname(file), "receipts")
    const archive = path.join(directory, fs.readdirSync(directory)[0]!)
    fs.renameSync(archive, `${archive}.preserved`)
    const database = new Database(file)
    database.prepare("UPDATE feedback SET data=?,archive_hash=NULL,conversation=NULL,message=NULL").run(JSON.stringify(before))
    database.close()
    const nativeOpen = (await vi.importActual<typeof import("node:fs")>("node:fs")).openSync
    const hook = vi.spyOn(fs, "openSync").mockImplementation((target, flags, mode) => {
      if (target === archive) throw Object.assign(new Error("archive disk failure"), { code: "EIO" })
      return nativeOpen(target, flags, mode)
    })
    try {
      expect(() => store.completeDelivery(record.id, "owner", "sender", receipt)).toThrow("archive disk failure")
      expect(store.read(record.id, "owner")?.delivery.state).toBe("unknown")
    } finally { hook.mockRestore() }
  })

  it("refuses a receipt file swapped during its descriptor read, even when replacement bytes match", async () => {
    const { store, file } = open()
    const record = store.submit(input())
    store.claimReview(record.id, "owner", "worker")
    store.completeReview(record.id, "owner", "worker", "Recorded.")
    store.claimDelivery(record.id, "owner", "sender")
    store.completeDelivery(record.id, "owner", "sender", { state: "sent", conversationId: "chat", messageId: "activity" })
    const directory = path.join(path.dirname(file), "receipts")
    const archive = path.join(directory, fs.readdirSync(directory)[0]!)
    const replacement = `${archive}.replacement`
    fs.writeFileSync(replacement, fs.readFileSync(archive), { mode: 0o600 })
    const nativeRead = (await vi.importActual<typeof import("node:fs")>("node:fs")).readFileSync
    const hook = vi.spyOn(fs, "readFileSync").mockImplementation((...args) => {
      const result = nativeRead(...args)
      if (typeof args[0] === "number") {
        fs.renameSync(archive, `${archive}.preserved`)
        fs.renameSync(replacement, archive)
      }
      return result
    })
    try { expect(() => store.read(record.id, "owner")).toThrow("archive changed") }
    finally { hook.mockRestore() }
  })

  it("reconciles and archives permanently uncertain review and delivery records to reclaim full 512 capacity", async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "shepherd-feedback-reclaim-"))
    const file = feedbackStorePath(root)
    const store = openFeedbackStore(file)
    stores.push(store)
    const sense = () => ({ kind: "daemon_lifecycle" as const, enabled: false as const, processState: "stopped" as const, checkedAt: new Date().toISOString() })
    const actor = { kind: "local_owner_administration" as const, actorId: "owner" }

    // 1. Permanently uncertain claimed review (crashed worker mid-review)
    const claimedReview = store.submit(input())
    store.claimReview(claimedReview.id, "owner", "crashed-worker")

    // 2. Permanently uncertain failed review (review uncertain, delivery still pending)
    const uncertainReview = store.submit(input())
    store.claimReview(uncertainReview.id, "owner", "worker-2")
    store.completeReview(uncertainReview.id, "owner", "worker-2", "Could not confirm review.", "provider failed")

    // 3. Permanently uncertain delivery (review complete, delivery unknown with conversation binding)
    const uncertainDelivery = store.submit(input())
    store.claimReview(uncertainDelivery.id, "owner", "worker-3")
    store.completeReview(uncertainDelivery.id, "owner", "worker-3", "Recorded guidance.")
    store.claimDelivery(uncertainDelivery.id, "owner", "sender-3")
    store.completeDelivery(uncertainDelivery.id, "owner", "sender-3", {
      state: "unknown", conversationId: "private-chat-3", reason: "timeout after submit",
    })

    // 4. Permanently uncertain both review and delivery (crashed mid-send with active delivery owner)
    const uncertainBoth = store.submit(input())
    store.claimReview(uncertainBoth.id, "owner", "worker-4")
    store.completeReview(uncertainBoth.id, "owner", "worker-4", "Could not confirm review.", "interrupted")
    store.claimDelivery(uncertainBoth.id, "owner", "crashed-sender")

    // Fill remaining 508 hot-queue slots to reach the exact 512 ceiling.
    for (let index = 0; index < 508; index++) store.submit(input())
    expect(() => store.submit(input())).toThrow("hot queue capacity")

    const beforeSnapshot = readFeedbackSnapshot(file, { actorId: "owner", limit: 10 })
    expect(beforeSnapshot).toMatchObject({ state: "ready", schemaVersion: 2, revision: 0, activeCount: 512, capacityLimit: 512, uncertainCount: 4, archivedCount: 0, reconciledCount: 0 })
    expect(beforeSnapshot.nextCursor).toMatch(/^feedback:/)

    // Reconcile all four uncertain records via the explicit authorized path.
    const r1 = store.reconcile({
      id: claimedReview.id, actorId: "owner", expectedRevision: 0, requestId: "req-1", actor, approved: true,
      resolution: "archived_uncertain_review", reason: "Worker crashed mid-review; verified manually token=secret123", sense: sense(),
    })
    expect(r1).toMatchObject({
      revision: 1, feedbackId: claimedReview.id, actorId: "owner", requestId: "req-1",
      resolution: "archived_uncertain_review", originalReviewState: "claimed", originalDeliveryState: "pending",
      conversationId: null, messageId: null, receipt: claimedReview.receipt,
    })
    expect(r1.reason).not.toContain("secret123")

    // Idempotent retry of the exact same request returns the original receipt without re-mutating revision.
    expect(store.reconcile({
      id: claimedReview.id, actorId: "owner", expectedRevision: 0, requestId: "req-1", actor, approved: true,
      resolution: "archived_uncertain_review", reason: "Worker crashed mid-review; verified manually token=secret123", sense: sense(),
    })).toEqual(r1)
    expect(store.revision()).toBe(1)

    const r2 = store.reconcile({
      id: uncertainReview.id, actorId: "owner", expectedRevision: 1, requestId: "req-2", actor, approved: true,
      resolution: "archived_uncertain_review", reason: "Operator inspected guidance and waived delivery", sense: sense(),
    })
    expect(r2).toMatchObject({ revision: 2, originalReviewState: "uncertain", originalDeliveryState: "pending" })

    const r3 = await reconcileShepherdFeedback(root, {
      id: uncertainDelivery.id, actorId: "owner", expectedRevision: 2, requestId: "req-3", actor, approved: true,
      resolution: "archived_uncertain_delivery", reason: "Confirmed Teams message externally",
      expectedConversationId: "private-chat-3", sense: sense(),
    })
    expect(r3).toMatchObject({
      revision: 3, originalReviewState: "complete", originalDeliveryState: "unknown",
      conversationId: "private-chat-3", messageId: null, receipt: uncertainDelivery.receipt,
    })

    const r4 = store.reconcile({
      id: uncertainBoth.id, actorId: "owner", expectedRevision: 3, requestId: "req-4", actor, approved: true,
      resolution: "archived_uncertain_delivery", reason: "Sender crashed mid-send; archiving without replay", sense: sense(),
    })
    expect(r4).toMatchObject({ revision: 4, originalReviewState: "uncertain", originalDeliveryState: "unknown" })

    // Four hot-queue slots were reclaimed: four new legitimate submissions succeed, fifth hits 512 again.
    for (let index = 0; index < 4; index++) store.submit(input())
    expect(() => store.submit(input())).toThrow("hot queue capacity")

    // Preserved immutable receipts, actor/conversation binding, idempotency, and zero replay on archived records.
    const readClaimed = store.read(claimedReview.id, "owner")!
    expect(readClaimed.receipt).toBe(claimedReview.receipt)
    expect(readClaimed.review.state).toBe("claimed")
    expect(readClaimed.reconciliation).toEqual(r1)
    expect(store.read(uncertainDelivery.id, "owner")?.delivery.conversationId).toBe("private-chat-3")
    expect(store.pending().some(item => [claimedReview.id, uncertainReview.id, uncertainDelivery.id, uncertainBoth.id].includes(item.id))).toBe(false)
    expect(store.claimReview(claimedReview.id, "owner", "late-worker")).toBeNull()
    expect(store.claimDelivery(uncertainReview.id, "owner", "late-sender")).toBeNull()
    expect(() => store.completeReview(claimedReview.id, "owner", "crashed-worker", "late result")).toThrow("already archived")
    expect(() => store.completeDelivery(uncertainBoth.id, "owner", "crashed-sender", { state: "pending" })).toThrow("already archived")
    // Re-submitting with same ID & body returns archived record without consuming capacity; changed body refuses.
    expect(store.submit({ ...claimedReview })).toMatchObject({ id: claimedReview.id, receipt: claimedReview.receipt, reconciliation: r1 })
    expect(() => store.submit({ ...claimedReview, bodyHash: "b".repeat(64) })).toThrow("different")

    const afterEntry = readFeedbackSnapshot(file, { actorId: "owner", limit: 1, id: uncertainDelivery.id })
    expect(afterEntry).toMatchObject({
      state: "ready", revision: 4, activeCount: 512, uncertainCount: 0, archivedCount: 4, reconciledCount: 4, nextCursor: null,
      entries: [expect.objectContaining({
        id: uncertainDelivery.id, archived: true, uncertain: false, eligibleResolutions: [],
        delivery: expect.objectContaining({ state: "unknown", conversationId: "private-chat-3" }),
        reconciliation: r3,
      })],
    })
  }, 30_000)

  it("refuses unauthorized, malformed, stale, conflicting, healthy, mismatched, and missing reconciliations", async () => {
    const missingRoot = fs.mkdtempSync(path.join(os.tmpdir(), "shepherd-feedback-missing-"))
    const actor = { kind: "local_owner_administration" as const, actorId: "owner" }
    const freshSense = () => ({ kind: "daemon_lifecycle" as const, enabled: false as const, processState: "stopped" as const, checkedAt: new Date().toISOString() })
    await expect(reconcileShepherdFeedback(missingRoot, null as unknown as FeedbackReconciliationRequest)).rejects.toThrow("authorization")
    await expect(reconcileShepherdFeedback(missingRoot, {
      id: `feedback:${randomUUID()}`, actorId: "owner", expectedRevision: 0, requestId: "req-missing",
      actor, approved: true, resolution: "archived_uncertain_review", reason: "missing store", sense: freshSense(),
    })).rejects.toThrow("missing")
    expect(fs.existsSync(path.join(missingRoot, "state"))).toBe(false)

    const { store, file } = open()
    const pendingRec = store.submit(input())
    const reviewedPending = store.submit(input())
    store.claimReview(reviewedPending.id, "owner", "w1")
    store.completeReview(reviewedPending.id, "owner", "w1", "Done.")
    const sentRec = store.submit(input())
    store.claimReview(sentRec.id, "owner", "w2")
    store.completeReview(sentRec.id, "owner", "w2", "Done.")
    store.claimDelivery(sentRec.id, "owner", "s2")
    store.completeDelivery(sentRec.id, "owner", "s2", { state: "sent", conversationId: "chat-sent", messageId: "msg-sent" })
    const claimedRec = store.submit(input())
    store.claimReview(claimedRec.id, "owner", "w3")
    const unknownDelivery = store.submit(input())
    store.claimReview(unknownDelivery.id, "owner", "w4")
    store.completeReview(unknownDelivery.id, "owner", "w4", "Done.")
    store.claimDelivery(unknownDelivery.id, "owner", "s4")
    store.completeDelivery(unknownDelivery.id, "owner", "s4", { state: "unknown", conversationId: "chat-4", reason: "timeout" })

    const base: FeedbackReconciliationRequest = {
      id: claimedRec.id, actorId: "owner", expectedRevision: 0, requestId: "valid-req", actor, approved: true,
      resolution: "archived_uncertain_review", reason: "Manual operator check", sense: freshSense(),
    }

    // Invalid authorization fields
    for (const bad of [
      { ...base, approved: false as unknown as true },
      { ...base, actor: { kind: "other" as unknown as "local_owner_administration", actorId: "owner" } },
      { ...base, actor: { kind: "local_owner_administration" as const, actorId: "other-actor" } },
      { ...base, reason: "   " },
      { ...base, reason: "bad\nline" },
      { ...base, reason: "x".repeat(1025) },
      { ...base, id: "not-feedback" },
      { ...base, requestId: "x".repeat(201) },
      { ...base, expectedRevision: -1 },
      { ...base, resolution: "guessed" as unknown as "archived_uncertain_review" },
      { ...base, expectedConversationId: "" },
    ]) {
      expect(() => store.reconcile(bad)).toThrow()
    }

    // Stale, future, or running sense proofs refused
    expect(() => store.reconcile({ ...base, sense: { ...freshSense(), checkedAt: new Date(Date.now() - 31_000).toISOString() } })).toThrow("stopped sense")
    expect(() => store.reconcile({ ...base, sense: { ...freshSense(), checkedAt: new Date(Date.now() + 5_000).toISOString() } })).toThrow("stopped sense")
    expect(() => store.reconcile({ ...base, sense: { ...freshSense(), enabled: true as unknown as false } })).toThrow("stopped sense")

    // Revision conflict, unknown request, already archived, non-uncertain, mismatched resolution, conversation mismatch
    expect(() => store.reconcile({ ...base, expectedRevision: 9 })).toThrow("revision conflict")
    expect(() => store.reconcile({ ...base, id: `feedback:${randomUUID()}` })).toThrow("unknown request")
    expect(() => store.reconcile({ ...base, id: sentRec.id })).toThrow("already archived")
    expect(() => store.reconcile({ ...base, id: pendingRec.id })).toThrow("not permanently uncertain")
    expect(() => store.reconcile({ ...base, id: reviewedPending.id })).toThrow("not permanently uncertain")
    expect(() => store.reconcile({ ...base, id: claimedRec.id, resolution: "archived_uncertain_delivery" })).toThrow("does not match")
    expect(() => store.reconcile({ ...base, id: unknownDelivery.id, resolution: "archived_uncertain_review" })).toThrow("does not match")
    expect(() => store.reconcile({
      ...base, id: unknownDelivery.id, resolution: "archived_uncertain_delivery", expectedConversationId: "wrong-chat",
    })).toThrow("conversation binding mismatch")

    // Reconcile once, then test reusing requestId with different args and corrupt stored request receipt
    store.reconcile(base)
    expect(() => store.reconcile({ ...base, reason: "Different reason with same request ID" })).toThrow("different arguments")

    const db = new Database(file)
    try {
      db.prepare("UPDATE feedback_reconciliation_requests SET receipt=? WHERE request_id=?").run(JSON.stringify({ bad: true }), base.requestId)
      expect(() => store.reconcile(base)).toThrow("invalid reconciliation request receipt schema")

      // Corrupt or missing reconciliation audit row on archived non-sent record fails closed
      db.prepare("UPDATE feedback_reconciliations SET data=? WHERE feedback_id=?").run(JSON.stringify({ bad: true }), claimedRec.id)
      expect(() => store.read(claimedRec.id, "owner")).toThrow("invalid reconciliation audit")
      db.prepare("DELETE FROM feedback_reconciliations WHERE feedback_id=?").run(claimedRec.id)
      expect(() => store.read(claimedRec.id, "owner")).toThrow("missing reconciliation audit")

      // Corrupt feedback_meta revision fails closed
      db.prepare("UPDATE feedback_meta SET revision=-1 WHERE singleton=1").run()
      expect(() => store.revision()).toThrow("revision schema")
    } finally { db.close() }
  })

  it("supports read-only snapshots across missing, v1, v2, pagination, and corrupt-state boundaries", () => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), "shepherd-feedback-snap-"))
    const file = path.join(dir, "feedback", "queue.sqlite")

    expect(() => readFeedbackSnapshot("relative.sqlite", { actorId: "owner", limit: 10 })).toThrow("path")
    expect(() => readFeedbackSnapshot(file, { actorId: "", limit: 10 })).toThrow("inspection options")
    expect(() => readFeedbackSnapshot(file, { actorId: "owner", limit: 0 })).toThrow("inspection options")
    expect(() => readFeedbackSnapshot(file, { actorId: "owner", limit: 201 })).toThrow("inspection options")
    expect(() => readFeedbackSnapshot(file, { actorId: "owner", limit: 10, id: "bad" })).toThrow("inspection ID")
    expect(() => readFeedbackSnapshot(file, { actorId: "owner", limit: 10, id: `feedback:${randomUUID()}`, cursor: "feedback:abc" })).toThrow("conflicting cursor")
    expect(() => readFeedbackSnapshot(file, { actorId: "owner", limit: 10, cursor: "bad-cursor" })).toThrow("cursor")
    expect(() => readFeedbackSnapshot(file, { actorId: "owner", limit: 10, cursor: `feedback:${Buffer.from(JSON.stringify({ after: "bad", revision: 0 })).toString("base64url")}` })).toThrow("cursor")

    // Missing dir and missing file both return missing without creating anything.
    expect(readFeedbackSnapshot(file, { actorId: "owner", limit: 10 })).toMatchObject({ state: "missing", schemaVersion: null, activeCount: null, capacityLimit: 512 })
    expect(fs.existsSync(path.dirname(file))).toBe(false)
    fs.mkdirSync(path.dirname(file), { recursive: true, mode: 0o700 })
    expect(readFeedbackSnapshot(file, { actorId: "owner", limit: 10 }).state).toBe("missing")
    expect(fs.existsSync(file)).toBe(false)

    // Populate a store and test pagination + cursor revision conflict + v1 readonly + v1->v2 migration.
    const store = openFeedbackStore(file)
    stores.push(store)
    const first = store.submit(input({ id: "feedback:11111111-1111-4111-8111-111111111111" }))
    const second = store.submit(input({ id: "feedback:22222222-2222-4222-8222-222222222222" }))
    store.claimReview(first.id, "owner", "w1")
    const page1 = readFeedbackSnapshot(file, { actorId: "owner", limit: 1 })
    expect(page1.entries.map(entry => entry.id)).toEqual([first.id])
    expect(page1.entries[0]).toMatchObject({ uncertain: true, eligibleResolutions: ["archived_uncertain_review"], archived: false })
    expect(page1.nextCursor).toBeTruthy()
    const page2 = readFeedbackSnapshot(file, { actorId: "owner", limit: 1, cursor: page1.nextCursor! })
    expect(page2.entries.map(entry => entry.id)).toEqual([second.id])
    expect(page2.nextCursor).toBeNull()

    // Reconcile first record to bump revision, proving stale cursor fails closed.
    store.reconcile({
      id: first.id, actorId: "owner", expectedRevision: 0, requestId: "bump-rev",
      actor: { kind: "local_owner_administration", actorId: "owner" }, approved: true,
      resolution: "archived_uncertain_review", reason: "bump",
      sense: { kind: "daemon_lifecycle", enabled: false, processState: "stopped", checkedAt: new Date().toISOString() },
    })
    expect(() => readFeedbackSnapshot(file, { actorId: "owner", limit: 1, cursor: page1.nextCursor! })).toThrow("revision conflict")
    store.close()

    // Simulate legacy v1 database: read-only snapshot reads without mutating; archived non-sent row on v1 fails closed; writer migrates cleanly.
    const db = new Database(file)
    try {
      db.exec("DROP TABLE feedback_meta; DROP TABLE feedback_reconciliation_requests; DROP TABLE feedback_reconciliations;")
      db.pragma("user_version = 1")
      expect(() => readFeedbackSnapshot(file, { actorId: "owner", limit: 10 })).toThrow("missing reconciliation audit")
      db.prepare("DELETE FROM feedback WHERE id=?").run(first.id)
      const v1Snap = readFeedbackSnapshot(file, { actorId: "owner", limit: 10 })
      expect(v1Snap).toMatchObject({ state: "ready", schemaVersion: 1, revision: 0, activeCount: 1, reconciledCount: 0 })
      db.pragma("user_version = 99")
      expect(() => readFeedbackSnapshot(file, { actorId: "owner", limit: 10 })).toThrow("schema")
      db.pragma("user_version = 1")
    } finally { db.close() }

    const migrated = openFeedbackStore(file)
    stores.push(migrated)
    expect(migrated.revision()).toBe(0)
    expect(migrated.read(second.id, "owner")?.id).toBe(second.id)
  })
})
