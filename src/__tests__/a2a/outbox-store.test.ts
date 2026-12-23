import * as fs from "node:fs"
import * as path from "node:path"
import { afterEach, describe, expect, it, vi } from "vitest"
import { registerGlobalLogSink, type LogEvent } from "../../nerves"
import { createTmpBundle, type TmpBundleHandle } from "../test-helpers/tmpdir-bundle"
import { FileOutboxStore, OUTBOX_LIST_MAX_CHARS, OUTBOX_MAX_BODY_CHARS, OUTBOX_MAX_ENTRIES, isOutboxEntryId, outboxRoot } from "../../a2a/outbox-store"

const filesystem = vi.hoisted(() => ({ afterReceiptRead: null as (() => void) | null }))
vi.mock("node:fs", async (original) => {
  const actual = await original<typeof import("node:fs")>()
  return {
    ...actual,
    readFileSync: (...args: Parameters<typeof actual.readFileSync>) => {
      const value = actual.readFileSync(...args)
      if (String(args[0]).includes(`${path.sep}.receipts${path.sep}`)) filesystem.afterReceiptRead?.()
      return value
    },
  }
})

let tmp: TmpBundleHandle | null = null
afterEach(() => { filesystem.afterReceiptRead = null; tmp?.cleanup(); tmp = null })
function store() { tmp = createTmpBundle({ agentName: `outbox-${Date.now()}-${Math.random().toString(36).slice(2, 10)}` }); return { store: new FileOutboxStore(tmp.agentRoot), agentRoot: tmp.agentRoot } }

describe("peer outbox store", () => {
  it("appends sortable entries per friend and lists them oldest first after a cursor", () => {
    const { store: outbox } = store()
    const a = outbox.append("peer-a", { kind: "failure_report", body: "one", meta: { reportId: "r1" } }, 1_760_000_000_000)
    const b = outbox.append("peer-a", { kind: "await_outcome", body: "two" }, 1_760_000_000_001)
    outbox.append("peer-b", { kind: "failure_report", body: "other peer" }, 1_760_000_000_002)
    expect(isOutboxEntryId(a.id)).toBe(true)
    expect(a.meta).toEqual({ reportId: "r1" })
    expect(b.meta).toBeUndefined()
    const all = outbox.list("peer-a")
    expect(all.entries.map((entry) => entry.body)).toEqual(["one", "two"])
    expect(all).toMatchObject({ nextCursor: b.id, more: false })
    expect(outbox.list("peer-a", { since: a.id }).entries.map((entry) => entry.id)).toEqual([b.id])
    expect(outbox.list("peer-a", { since: b.id })).toEqual({ entries: [], nextCursor: null, more: false })
    expect(outbox.list("nobody")).toEqual({ entries: [], nextCursor: null, more: false })
    expect(outbox.list("peer-b").entries.map((entry) => entry.body)).toEqual(["other peer"])
  })

  it("keeps every message sent in the same millisecond, in the order they were sent", () => {
    const { store: outbox } = store()
    const bodies = Array.from({ length: 40 }, (_, i) => `message ${i}`)
    const sent = bodies.map((body) => outbox.append("p", { kind: "k", body }, 1_760_000_000_000))
    expect(new Set(sent.map((entry) => entry.id)).size).toBe(40)
    expect(sent.every((entry) => isOutboxEntryId(entry.id))).toBe(true)
    expect(outbox.list("p", { limit: 50 }).entries.map((entry) => entry.body)).toEqual(bodies)
  })

  it("limits a listing by count and by size, and flags that more remain", () => {
    const { store: outbox } = store()
    for (let i = 0; i < 5; i += 1) outbox.append("p", { kind: "k", body: `body ${i}` }, 1_760_000_000_000 + i)
    const limited = outbox.list("p", { limit: 2 })
    expect(limited.entries).toHaveLength(2)
    expect(limited.more).toBe(true)
    expect(outbox.list("p", { limit: 0 }).entries).toHaveLength(1)
    expect(outbox.list("p", { limit: 1_000 }).entries).toHaveLength(5)
    const big = store().store
    for (let i = 0; i < 4; i += 1) big.append("p", { kind: "k", body: "x".repeat(OUTBOX_MAX_BODY_CHARS) }, 1_760_000_000_000 + i)
    const sized = big.list("p")
    expect(sized.entries.length).toBeGreaterThan(0)
    expect(JSON.stringify(sized.entries).length).toBeLessThanOrEqual(OUTBOX_LIST_MAX_CHARS + 10)
    expect(sized.more).toBe(true)
  })

  it("caps a body, skips unreadable files and drops the oldest entries beyond the cap", () => {
    const { store: outbox, agentRoot } = store()
    const capped = outbox.append("p", { kind: "k", body: "y".repeat(OUTBOX_MAX_BODY_CHARS + 50) }, 1_760_000_000_000)
    expect(capped.body).toHaveLength(OUTBOX_MAX_BODY_CHARS)
    const dir = path.join(outboxRoot(agentRoot), "p")
    fs.writeFileSync(path.join(dir, "1760000000005-aaaaaa.json"), "{broken")
    fs.writeFileSync(path.join(dir, "1760000000006-bbbbbb.json"), JSON.stringify({ id: "wrong" }))
    fs.writeFileSync(path.join(dir, "notes.txt"), "ignored")
    expect(outbox.list("p").entries.map((entry) => entry.id)).toEqual([capped.id])
    for (let i = 0; i < OUTBOX_MAX_ENTRIES + 3; i += 1) outbox.append("q", { kind: "k", body: String(i) }, 1_760_000_100_000 + i)
    expect(fs.readdirSync(path.join(outboxRoot(agentRoot), "q"))).toHaveLength(OUTBOX_MAX_ENTRIES)
    expect(outbox.list("q", { limit: 1 }).entries[0]!.body).toBe("3")
  })

  it("warns once per append that drops unread entries, and says nothing below the cap", () => {
    const events: LogEvent[] = []
    const stop = registerGlobalLogSink((entry) => { events.push(entry) })
    try {
      const { store: outbox } = store()
      const warn = () => events.filter((entry) => entry.event === "senses.a2a_outbox_evicted")
      for (let i = 0; i < OUTBOX_MAX_ENTRIES; i += 1) outbox.append("w", { kind: "k", body: String(i) }, 1_760_000_200_000 + i)
      expect(warn()).toHaveLength(0)
      outbox.append("w", { kind: "k", body: "over" }, 1_760_000_300_000)
      expect(warn()).toHaveLength(1)
      expect(warn()[0]).toMatchObject({ level: "warn", meta: { friendId: "w", evicted: 1, cap: OUTBOX_MAX_ENTRIES } })
    } finally {
      stop()
    }
  })

  it("acks only this friend's own entries and reports the rest as unknown", () => {
    const { store: outbox } = store()
    const mine = outbox.append("mine", { kind: "k", body: "m" }, 1_760_000_000_000)
    const theirs = outbox.append("theirs", { kind: "k", body: "t" }, 1_760_000_000_001)
    expect(outbox.ack("mine", [theirs.id, "../../escape", mine.id, mine.id])).toEqual({ acked: [mine.id], unknown: [theirs.id, "../../escape", mine.id] })
    expect(outbox.list("theirs").entries).toHaveLength(1)
    expect(outbox.list("mine").entries).toHaveLength(0)
    expect(outbox.ack("mine", [])).toEqual({ acked: [], unknown: [] })
  })

  it("refuses a friend id that could leave the outbox directory", () => {
    const { store: outbox } = store()
    expect(() => outbox.append("../escape", { kind: "k", body: "x" })).toThrow("outbox friend id is invalid")
    expect(() => outbox.list("a/b")).toThrow("outbox friend id is invalid")
    expect(isOutboxEntryId(5)).toBe(false)
  })

  it("appendOnce posts a delivery once while it is unacked and again after the peer has cleared it", async () => {
    const { store: outbox } = store()
    const first = await outbox.appendOnce("peer-a", "await:x:resolved", { kind: "await_outcome", body: "done", meta: { awaitName: "x" } }, 1_760_000_000_000)
    expect(first.meta).toEqual({ awaitName: "x", dedupeKey: "await:x:resolved" })
    expect((await outbox.appendOnce("peer-a", "await:x:resolved", { kind: "await_outcome", body: "done" }, 1_760_000_000_500)).id).toBe(first.id)
    expect((await outbox.appendOnce("peer-a", "await:y:resolved", { kind: "await_outcome", body: "other" }, 1_760_000_001_000)).id).not.toBe(first.id)
    expect(outbox.list("peer-a").entries).toHaveLength(2)
    outbox.ack("peer-a", [first.id])
    expect((await outbox.appendOnce("peer-a", "await:x:resolved", { kind: "await_outcome", body: "done" }, 1_760_000_002_000)).id).not.toBe(first.id)
  })

  it("appendOnce posts once even when several senders retry the same delivery at the same moment", async () => {
    const { store: outbox } = store()
    const entries = await Promise.all(Array.from({ length: 6 }, () => outbox.appendOnce("peer-a", "await:z:resolved", { kind: "await_outcome", body: "done" })))
    expect(new Set(entries.map((entry) => entry.id)).size).toBe(1)
    expect(outbox.list("peer-a").entries).toHaveLength(1)
  })

  it("durable deliveries retain only an identity receipt across ack and can finish a pre-append intent", async () => {
    const { store: outbox, agentRoot } = store()
    const input = { kind: "failure_report", body: "private report", durable: true as const }
    const first = await outbox.appendOnce("peer", "report:r", input, 1_760_000_000_000)
    expect((await outbox.appendOnce("peer", "report:r", input)).id).toBe(first.id)
    const dir = path.join(outboxRoot(agentRoot), ".receipts", "peer")
    const receiptFile = path.join(dir, fs.readdirSync(dir)[0])
    expect(fs.readFileSync(receiptFile, "utf8")).not.toContain("private report")
    // A durable intent exists before append; losing an unacked entry resumes the same id.
    fs.rmSync(path.join(outboxRoot(agentRoot), "peer", `${first.id}.json`))
    expect((await outbox.appendOnce("peer", "report:r", input)).id).toBe(first.id)
    outbox.ack("peer", [first.id])
    expect((await outbox.appendOnce("peer", "report:r", input)).id).toBe(first.id)
    expect(outbox.list("peer").entries).toEqual([])
    outbox.forgetOnce("peer", "report:r")
    expect(fs.existsSync(receiptFile)).toBe(false)
    expect((await outbox.appendOnce("peer", "report:r", input)).id).not.toBe(first.id)
    fs.writeFileSync(receiptFile, '{"id":"invalid","acknowledged":false}')
    await expect(outbox.appendOnce("peer", "report:r", input)).rejects.toThrow("invalid durable outbox receipt")
    fs.writeFileSync(receiptFile, JSON.stringify({ id: first.id, acknowledged: false }))
    fs.rmSync(path.join(outboxRoot(agentRoot), "peer", fs.readdirSync(path.join(outboxRoot(agentRoot), "peer"))[0]))
    filesystem.afterReceiptRead = () => {
      filesystem.afterReceiptRead = null
      fs.rmSync(receiptFile)
    }
    await expect(outbox.appendOnce("peer", "report:r", input)).rejects.toThrow("receipt disappeared")
    const invalid = outbox.append("other", { kind: "k", body: "x", meta: { durableOnce: true } })
    expect(() => outbox.ack("other", [invalid.id])).toThrow("no dedupe key")
    expect(outbox.list("other").entries).toHaveLength(1)
  })
})
