import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { describe, expect, it } from "vitest"
import type { BlobServiceClient } from "@azure/storage-blob"
import {
  buildEncryptedStoredMailMessage,
  provisionMailboxRegistry,
  resolveMailAddress,
  type StoredMailMessage,
} from "../../mailroom/core"
import {
  AzureBlobMailroomStore,
  canonicalMailIndexRecordSnapshot,
  decryptBlobMessages,
} from "../../mailroom/blob-store"
import type { MailMessageIndexRecord } from "../../mailroom/file-store"
import { decryptMessages, ingestRawMailToStore } from "../../mailroom/file-store"
import { resetMailSearchCacheForTests, searchMailSearchCache } from "../../mailroom/search-cache"

interface FakeBlobState {
  data?: Buffer
  downloads: number
  uploads: number
  deletes: number
  uploadOptions?: Array<{ conditions?: { ifNoneMatch?: string } } | undefined>
  existsFalseRemaining?: number
  existsFailureError?: unknown
  uploadFailureError?: unknown
  stall?: boolean
  downloadDelayMs?: number
  downloadFailuresRemaining?: number
  downloadFailureMessage?: string
  downloadFailureError?: unknown
  lastModified?: Date
}

class FakeBlockBlobClient {
  constructor(private readonly container: FakeContainerClient, readonly name: string) {}

  private state(): FakeBlobState {
    const existing = this.container.blobs.get(this.name)
    if (existing) return existing
    const created: FakeBlobState = { downloads: 0, uploads: 0, deletes: 0 }
    this.container.blobs.set(this.name, created)
    return created
  }

  async exists(): Promise<boolean> {
    const state = this.state()
    if (state.existsFalseRemaining && state.existsFalseRemaining > 0) {
      state.existsFalseRemaining -= 1
      return false
    }
    if (state.existsFailureError !== undefined) throw state.existsFailureError
    return state.data !== undefined
  }

  async downloadToBuffer(_offset?: number, _count?: number, options?: { abortSignal?: AbortSignal }): Promise<Buffer> {
    const state = this.state()
    state.downloads += 1
    this.container.activeDownloads += 1
    this.container.maxConcurrentDownloads = Math.max(this.container.maxConcurrentDownloads, this.container.activeDownloads)
    try {
      if (state.downloadFailuresRemaining && state.downloadFailuresRemaining > 0) {
        state.downloadFailuresRemaining -= 1
        throw state.downloadFailureError ?? new Error(state.downloadFailureMessage ?? "synthetic download failure")
      }
      if (state.stall) {
        await new Promise<never>((_resolve, reject) => {
          options?.abortSignal?.addEventListener("abort", () => reject(new DOMException("The operation was aborted.", "AbortError")), { once: true })
        })
      }
      if (state.downloadDelayMs && state.downloadDelayMs > 0) {
        await waitForAbortableDelay(state.downloadDelayMs, options?.abortSignal)
      }
      if (!state.data) throw new Error(`missing blob ${this.name}`)
      return Buffer.from(state.data)
    } finally {
      this.container.activeDownloads -= 1
    }
  }

  async uploadData(data: Buffer, options?: {
    abortSignal?: AbortSignal
    conditions?: { ifNoneMatch?: string }
  }): Promise<void> {
    const state = this.state()
    state.uploads += 1
    state.uploadOptions ??= []
    state.uploadOptions.push(options)
    await this.container.waitAtMessageUploadBarrier(this.name)
    if (state.uploadFailureError !== undefined) throw state.uploadFailureError
    if (options?.conditions?.ifNoneMatch === "*" && state.data !== undefined) {
      throw Object.assign(new Error("The specified condition was not met."), {
        statusCode: 412,
        code: "ConditionNotMet",
      })
    }
    state.data = Buffer.from(data)
  }

  async deleteIfExists(): Promise<boolean> {
    const state = this.state()
    state.deletes += 1
    if (this.name.startsWith("raw/") && this.container.rawDeleteFailureError !== undefined) {
      throw this.container.rawDeleteFailureError
    }
    const existed = state.data !== undefined
    this.container.blobs.delete(this.name)
    return existed
  }
}

class FakeContainerClient {
  readonly blobs = new Map<string, FakeBlobState>()
  activeDownloads = 0
  maxConcurrentDownloads = 0
  createCalls = 0
  listError: unknown = null
  stallListing = false
  rawDeleteFailureError: unknown = undefined
  messageUploadBarrierSize = 0
  private messageUploadArrivals = 0
  private messageUploadWaiters: Array<() => void> = []

  async waitAtMessageUploadBarrier(name: string): Promise<void> {
    if (!name.startsWith("messages/") || this.messageUploadBarrierSize <= 0) return
    this.messageUploadArrivals += 1
    if (this.messageUploadArrivals >= this.messageUploadBarrierSize) {
      const waiters = this.messageUploadWaiters.splice(0)
      this.messageUploadBarrierSize = 0
      for (const release of waiters) release()
      return
    }
    await new Promise<void>((resolve) => this.messageUploadWaiters.push(resolve))
  }

  async createIfNotExists(): Promise<void> {
    this.createCalls += 1
    return undefined
  }

  getBlockBlobClient(name: string): FakeBlockBlobClient {
    return new FakeBlockBlobClient(this, name)
  }

  async *listBlobsFlat(options: { prefix?: string; abortSignal?: AbortSignal } = {}): AsyncGenerator<{ name: string; properties: { lastModified?: Date } }> {
    if (this.listError) throw this.listError
    if (this.stallListing) {
      await new Promise<never>((_resolve, reject) => {
        options.abortSignal?.addEventListener("abort", () => reject(new DOMException("The operation was aborted.", "AbortError")), { once: true })
      })
    }
    for (const [name, state] of [...this.blobs.entries()].sort((left, right) => left[0].localeCompare(right[0]))) {
      if (!state.data) continue
      if (!options.prefix || name.startsWith(options.prefix)) {
        yield { name, properties: { lastModified: state.lastModified } }
      }
    }
  }
}

class FakeBlobServiceClient {
  readonly container = new FakeContainerClient()

  getContainerClient(): FakeContainerClient {
    return this.container
  }
}

function resetBlobCounters(container: FakeContainerClient): void {
  for (const state of container.blobs.values()) {
    state.downloads = 0
    state.uploads = 0
    state.deletes = 0
  }
}

function totalDownloads(container: FakeContainerClient, prefix: string): number {
  return [...container.blobs.entries()]
    .filter(([name, state]) => name.startsWith(prefix) && state.data)
    .reduce((sum, [, state]) => sum + state.downloads, 0)
}

async function waitForAbortableDelay(ms: number, abortSignal?: AbortSignal): Promise<void> {
  await new Promise<void>((resolve, reject) => {
    const timer = setTimeout(() => {
      abortSignal?.removeEventListener("abort", onAbort)
      resolve()
    }, ms)
    const onAbort = () => {
      clearTimeout(timer)
      reject(new DOMException("The operation was aborted.", "AbortError"))
    }
    abortSignal?.addEventListener("abort", onAbort, { once: true })
  })
}

describe("AzureBlobMailroomStore", () => {
  const indexRecord = (overrides: Partial<MailMessageIndexRecord> = {}): MailMessageIndexRecord => ({
    schemaVersion: 1,
    id: "mail_a",
    agentId: "slugger",
    compartmentKind: "native",
    placement: "imbox",
    receivedAt: "2026-08-01T00:00:00.000Z",
    ...overrides,
  })

  it("builds an order-independent canonical message-index fingerprint", () => {
    const newer = indexRecord({ id: "mail_new", receivedAt: "2026-08-10T00:00:00.000Z" })
    const older = indexRecord({ id: "mail_old", placement: "screener", receivedAt: "2020-01-01T00:00:00.000Z" })

    const forward = canonicalMailIndexRecordSnapshot([newer, older])
    const reversed = canonicalMailIndexRecordSnapshot([older, newer])

    expect(forward).toEqual(reversed)
    expect(forward).toEqual(expect.objectContaining({
      visibleMessageCount: 2,
      oldestReceivedAt: "2020-01-01T00:00:00.000Z",
      newestReceivedAt: "2026-08-10T00:00:00.000Z",
    }))
    expect(forward.messageIndexFingerprint).toMatch(/^[a-f0-9]{64}$/)
  })

  it("changes the canonical fingerprint for old backfills and authority-visible metadata changes", () => {
    const current = indexRecord({ id: "mail_current", receivedAt: "2026-08-10T00:00:00.000Z" })
    const oldBackfill = indexRecord({ id: "mail_old", receivedAt: "2020-01-01T00:00:00.000Z" })
    const baseline = canonicalMailIndexRecordSnapshot([current])

    expect(canonicalMailIndexRecordSnapshot([current, oldBackfill]).messageIndexFingerprint)
      .not.toBe(baseline.messageIndexFingerprint)
    expect(canonicalMailIndexRecordSnapshot([{ ...current, placement: "screener" }]).messageIndexFingerprint)
      .not.toBe(baseline.messageIndexFingerprint)
  })

  it("returns a deterministic canonical snapshot for an empty corpus", () => {
    expect(canonicalMailIndexRecordSnapshot([])).toEqual({
      visibleMessageCount: 0,
      messageIndexFingerprint: expect.stringMatching(/^[a-f0-9]{64}$/),
    })
  })

  it("observes the complete hosted index-name corpus without creating, writing, or reading message bodies", async () => {
    const serviceClient = new FakeBlobServiceClient()
    const store = new AzureBlobMailroomStore({
      serviceClient: serviceClient as unknown as BlobServiceClient,
      containerName: "mailroom",
    })
    const names = [
      "message-index/slugger/8235587199999__native__imbox__~__mail_new.json",
      "message-index/slugger/8395932799999__native__screener__~__mail_dup.json",
      "message-index/slugger/8295932799999__native__imbox__~__mail_dup.json",
      "message-index/slugger/8195932799999__native__imbox__~__mail_dup_two.json",
      "message-index/slugger/8095932799999__native__screener__~__mail_dup_two.json",
      "message-index/slugger/not-a-valid-index.json",
      "message-index/slugger/7995932799999__delegated__imbox__hey__mail_retired_delegated.json",
    ]
    for (const name of names) {
      serviceClient.container.blobs.set(name, { data: Buffer.from("unused"), downloads: 0, uploads: 0, deletes: 0 })
    }
    serviceClient.container.blobs.set("messages/mail_new.json", { data: Buffer.from("secret body"), downloads: 0, uploads: 0, deletes: 0 })

    const observed = await store.observeMessageIndexAuthority("slugger")

    expect(observed).toEqual(expect.objectContaining({
      totalNameCount: 7,
      parsedRecordCount: 5,
      parseFailureCount: 2,
      duplicateIds: ["mail_dup", "mail_dup_two"],
      records: expect.arrayContaining([
        expect.objectContaining({ id: "mail_new" }),
        expect.objectContaining({ id: "mail_dup", placement: "screener" }),
        expect.objectContaining({ id: "mail_dup", placement: "imbox" }),
      ]),
    }))
    expect(observed.snapshot.visibleMessageCount).toBe(5)
    expect(serviceClient.container.createCalls).toBe(0)
    expect(totalDownloads(serviceClient.container, "messages/")).toBe(0)
    expect(totalDownloads(serviceClient.container, "message-index/")).toBe(0)
    expect([...serviceClient.container.blobs.values()].every((state) => state.uploads === 0 && state.deletes === 0)).toBe(true)
  })

  it("observes an empty hosted index corpus without treating absence as a legacy fallback", async () => {
    const serviceClient = new FakeBlobServiceClient()
    const store = new AzureBlobMailroomStore({
      serviceClient: serviceClient as unknown as BlobServiceClient,
      containerName: "mailroom",
    })

    await expect(store.observeMessageIndexAuthority("slugger")).resolves.toEqual({
      totalNameCount: 0,
      parsedRecordCount: 0,
      parseFailureCount: 0,
      duplicateIds: [],
      records: [],
      snapshot: canonicalMailIndexRecordSnapshot([]),
    })
    expect(serviceClient.container.createCalls).toBe(0)
  })

  it("reads a body selected by authoritative index without a create-if-missing operation", async () => {
    const serviceClient = new FakeBlobServiceClient()
    const store = new AzureBlobMailroomStore({
      serviceClient: serviceClient as unknown as BlobServiceClient,
      containerName: "mailroom",
    })
    serviceClient.container.blobs.set("messages/mail_indexed.json", {
      data: Buffer.from(JSON.stringify({ id: "mail_indexed", compartmentKind: "native" })),
      downloads: 0,
      uploads: 0,
      deletes: 0,
    })
    serviceClient.container.blobs.set("messages/mail_retired_delegated.json", {
      data: Buffer.from(JSON.stringify({ id: "mail_retired_delegated", compartmentKind: "delegated" })),
      downloads: 0,
      uploads: 0,
      deletes: 0,
    })

    await expect(store.getIndexedMessageById("mail_indexed")).resolves.toEqual(expect.objectContaining({ id: "mail_indexed" }))
    await expect(store.getIndexedMessageById("mail_retired_delegated")).resolves.toBeNull()
    await expect(store.getIndexedMessageById("mail_missing")).resolves.toBeNull()
    expect(serviceClient.container.createCalls).toBe(0)
  })

  it("counts partially numeric sort keys, invalid placements, and empty ids as malformed authority", async () => {
    const serviceClient = new FakeBlobServiceClient()
    const store = new AzureBlobMailroomStore({
      serviceClient: serviceClient as unknown as BlobServiceClient,
      containerName: "mailroom",
    })
    const names = [
      "message-index/slugger/8235587199999garbage__native__imbox__~__mail_partial_sort.json",
      "message-index/slugger/8235587199999__native__somewhere__~__mail_bad_placement.json",
      "message-index/slugger/8235587199999__native__imbox__~__.json",
    ]
    for (const name of names) {
      serviceClient.container.blobs.set(name, { data: Buffer.from("unused"), downloads: 0, uploads: 0, deletes: 0 })
    }

    await expect(store.observeMessageIndexAuthority("slugger")).resolves.toEqual(expect.objectContaining({
      totalNameCount: 3,
      parsedRecordCount: 0,
      parseFailureCount: 3,
      records: [],
    }))
  })

  it("surfaces hosted index authorization rejection without any mutation", async () => {
    const serviceClient = new FakeBlobServiceClient()
    const rejection = Object.assign(new Error("authorization denied"), { statusCode: 403 })
    serviceClient.container.listError = rejection
    const store = new AzureBlobMailroomStore({
      serviceClient: serviceClient as unknown as BlobServiceClient,
      containerName: "mailroom",
    })

    await expect(store.observeMessageIndexAuthority("slugger")).rejects.toBe(rejection)
    expect(serviceClient.container.createCalls).toBe(0)
  })

  it("preserves non-Error hosted index unavailability evidence", async () => {
    const serviceClient = new FakeBlobServiceClient()
    serviceClient.container.listError = "offline"
    const store = new AzureBlobMailroomStore({
      serviceClient: serviceClient as unknown as BlobServiceClient,
      containerName: "mailroom",
    })

    let rejection: unknown
    try {
      await store.observeMessageIndexAuthority("slugger")
    } catch (error) {
      rejection = error
    }
    expect(rejection).toBe("offline")
    expect(serviceClient.container.createCalls).toBe(0)
  })

  it("bounds a stalled hosted index observation and surfaces unavailability", async () => {
    const serviceClient = new FakeBlobServiceClient()
    serviceClient.container.stallListing = true
    const store = new AzureBlobMailroomStore({
      serviceClient: serviceClient as unknown as BlobServiceClient,
      containerName: "mailroom",
      blobOperationTimeoutMs: 5,
    })

    await expect(store.observeMessageIndexAuthority("slugger")).rejects.toThrow("timed out after 5ms")
    expect(serviceClient.container.createCalls).toBe(0)
  })

  it("exposes store-specific mail search cache options", () => {
    const serviceClient = new FakeBlobServiceClient()
    const cacheOptions = {
      cacheDirForAgent: (agentId: string) => path.join("/tmp/cache-root", agentId),
    }
    const configured = new AzureBlobMailroomStore({
      serviceClient: serviceClient as unknown as BlobServiceClient,
      containerName: "mailroom",
      mailSearchCache: cacheOptions,
    })
    const defaulted = new AzureBlobMailroomStore({
      serviceClient: serviceClient as unknown as BlobServiceClient,
      containerName: "mailroom",
    })

    expect(configured.mailSearchCacheOptions()).toBe(cacheOptions)
    expect(defaulted.mailSearchCacheOptions()).toEqual({})
  })

  it("domains encrypted storage by destination and the complete key identity tuple", async () => {
    const firstProvision = provisionMailboxRegistry({ agentId: "slugger" })
    const secondProvision = provisionMailboxRegistry({ agentId: "slugger" })
    const first = resolveMailAddress(firstProvision.registry, "slugger@ouro.bot")
    const second = resolveMailAddress(secondProvision.registry, "slugger@ouro.bot")
    if (!first || !second) throw new Error("expected slugger mailboxes")
    const envelope = { mailFrom: "owner@example.test", rcptTo: ["slugger@ouro.bot"] }
    const rawMime = Buffer.from("From: Ari <owner@example.test>\r\nTo: slugger@ouro.bot\r\nSubject: Tuple proof\r\n\r\nHello.\r\n")

    const baseline = await buildEncryptedStoredMailMessage({ resolved: first, envelope, rawMime })
    const samePublicKeyDifferentId = await buildEncryptedStoredMailMessage({
      resolved: { ...first, keyId: `${first.keyId}-rotated` },
      envelope,
      rawMime,
    })
    const sameIdDifferentMaterial = await buildEncryptedStoredMailMessage({
      resolved: { ...second, keyId: first.keyId },
      envelope,
      rawMime,
    })
    const otherDestination = await buildEncryptedStoredMailMessage({
      resolved: { ...first, agentId: "other", mailboxId: "mailbox_other", address: "other@ouro.bot" },
      envelope,
      rawMime,
    })

    expect(samePublicKeyDifferentId.message.id).toBe(baseline.message.id)
    expect(sameIdDifferentMaterial.message.id).toBe(baseline.message.id)
    expect(new Set([
      baseline.message.rawObject,
      samePublicKeyDifferentId.message.rawObject,
      sameIdDifferentMaterial.message.rawObject,
    ]).size).toBe(3)
    expect(otherDestination.message.id).not.toBe(baseline.message.id)
  })

  it("selects one immutable winner for concurrent same-destination encrypted ingests", async () => {
    const serviceClient = new FakeBlobServiceClient()
    serviceClient.container.messageUploadBarrierSize = 2
    const store = new AzureBlobMailroomStore({
      serviceClient: serviceClient as unknown as BlobServiceClient,
      containerName: "mailroom",
    })
    const firstProvision = provisionMailboxRegistry({ agentId: "slugger" })
    const secondProvision = provisionMailboxRegistry({ agentId: "slugger" })
    const first = resolveMailAddress(firstProvision.registry, "slugger@ouro.bot")
    const second = resolveMailAddress(secondProvision.registry, "slugger@ouro.bot")
    if (!first || !second) throw new Error("expected slugger mailboxes")
    const envelope = { mailFrom: "owner@example.test", rcptTo: ["slugger@ouro.bot"] }
    const rawMime = Buffer.from("From: Ari <owner@example.test>\r\nTo: slugger@ouro.bot\r\nSubject: Concurrent proof\r\n\r\nHello.\r\n")

    const results = await Promise.all([
      store.putRawMessage({ resolved: first, envelope, rawMime }),
      store.putRawMessage({ resolved: second, envelope, rawMime }),
    ])

    expect(results.map((result) => result.created).sort()).toEqual([false, true])
    expect(results[0]?.message).toEqual(results[1]?.message)
    const winner = results[0]?.message
    if (!winner) throw new Error("expected committed winner")
    expect(await store.getMessage(winner.id)).toEqual(winner)
    expect(serviceClient.container.blobs.get(`messages/${winner.id}.json`)?.uploadOptions).toEqual([
      expect.objectContaining({ conditions: { ifNoneMatch: "*" } }),
      expect.objectContaining({ conditions: { ifNoneMatch: "*" } }),
    ])
    const keys = { ...firstProvision.keys, ...secondProvision.keys }
    expect((await store.readRawMime(winner, keys))?.toString("utf-8")).toContain("Concurrent proof")
    expect(decryptMessages([winner], keys)[0]?.private.subject).toBe("Concurrent proof")
    const liveRawObjects = [...serviceClient.container.blobs.entries()]
      .filter(([name, state]) => name.startsWith(`raw/${winner.id}`) && state.data)
      .map(([name]) => name)
    expect(liveRawObjects).toEqual([winner.rawObject])
  })

  describe("sweepOrphanedEncryptedRaw", () => {
    const now = new Date("2026-11-17T12:00:00.000Z")
    const old = new Date("2026-11-01T00:00:00.000Z")
    const fp = "a".repeat(64)

    async function seed() {
      const serviceClient = new FakeBlobServiceClient()
      const store = new AzureBlobMailroomStore({
        serviceClient: serviceClient as unknown as BlobServiceClient,
        containerName: "mailroom",
      })
      const provision = provisionMailboxRegistry({ agentId: "slugger" })
      const resolved = resolveMailAddress(provision.registry, "slugger@ouro.bot")
      if (!resolved) throw new Error("expected mailbox")
      const { message } = await store.putRawMessage({
        resolved,
        envelope: { mailFrom: "owner@example.test", rcptTo: ["slugger@ouro.bot"] },
        rawMime: Buffer.from("From: a@example.test\r\nTo: slugger@ouro.bot\r\nSubject: Sweep\r\n\r\nHi\r\n"),
      })
      const blobs = serviceClient.container.blobs
      const put = (name: string, lastModified: Date, data = "{}") => {
        blobs.set(name, { data: Buffer.from(data), downloads: 0, uploads: 0, deletes: 0, lastModified })
      }
      blobs.get(message.rawObject)!.lastModified = old
      return { store, blobs, message, put }
    }

    it("deletes old unreferenced encrypted raw objects and keeps referenced, young, and non-encrypted ones", async () => {
      const { store, blobs, message, put } = await seed()
      put(`raw/mail_orphan.${fp}.json`, old)
      put(`raw/mail_young.${fp}.json`, new Date("2026-11-17T11:00:00.000Z"))
      put("raw/mail_legacy.eml", old)

      const dry = await store.sweepOrphanedEncryptedRaw({ now, dryRun: true })
      expect(dry).toEqual({ scanned: 3, referenced: 1, orphaned: 2, deletable: 1, deleted: 0, skippedYoung: 1, dryRun: true })
      expect(blobs.has(`raw/mail_orphan.${fp}.json`)).toBe(true)

      const result = await store.sweepOrphanedEncryptedRaw({ now })
      expect(result).toEqual({ scanned: 3, referenced: 1, orphaned: 2, deletable: 1, deleted: 1, skippedYoung: 1, dryRun: false })
      expect(blobs.has(`raw/mail_orphan.${fp}.json`)).toBe(false)
      expect(blobs.has(message.rawObject)).toBe(true)
      expect(blobs.has(`raw/mail_young.${fp}.json`)).toBe(true)
      expect(blobs.has("raw/mail_legacy.eml")).toBe(true)
    })

    it("keeps objects without a modification time and any object a message references at delete time", async () => {
      const { store, blobs, message, put } = await seed()
      put(`raw/mail_unknown.${fp}.json`, undefined as unknown as Date)
      const lateName = `raw/${message.id}.${"b".repeat(64)}.json`
      put(lateName, old)
      const original = store.sweepOrphanedEncryptedRaw.bind(store)
      // Commit lands after the scan: the owner now points at the late object.
      const container = (store as unknown as { container: FakeContainerClient }).container
      const realList = container.listBlobsFlat.bind(container)
      let rawListed = false
      container.listBlobsFlat = async function* (options = {}) {
        yield* realList(options)
        if (options.prefix === "raw/" && !rawListed) {
          rawListed = true
          blobs.get(`messages/${message.id}.json`)!.data = Buffer.from(JSON.stringify({ ...message, rawObject: lateName }))
        }
      }
      const result = await original({ now })
      expect(result.deleted).toBe(0)
      expect(blobs.has(lateName)).toBe(true)
      expect(blobs.has(`raw/mail_unknown.${fp}.json`)).toBe(true)
    })

    it("fails closed without deleting when a committed message has no raw reference or cannot be read", async () => {
      const { store, blobs, put } = await seed()
      put(`raw/mail_orphan.${fp}.json`, old)
      put("messages/mail_bad.json", old, "{}")
      await expect(store.sweepOrphanedEncryptedRaw({ now })).rejects.toThrow("no raw reference")
      blobs.delete("messages/mail_bad.json")
      put("messages/mail_garbled.json", old, "not json")
      await expect(store.sweepOrphanedEncryptedRaw({ now })).rejects.toThrow()
      expect(blobs.has(`raw/mail_orphan.${fp}.json`)).toBe(true)
    })

    it("defaults the clock and grace period, and honors an explicit grace period", async () => {
      const { store, blobs, put } = await seed()
      put(`raw/mail_orphan.${fp}.json`, old)
      const defaults = await store.sweepOrphanedEncryptedRaw()
      expect(defaults.deleted).toBe(1)
      put(`raw/mail_recent.${fp}.json`, new Date())
      const zeroGrace = await store.sweepOrphanedEncryptedRaw({ minAgeMs: 0 })
      expect(zeroGrace.deleted).toBe(1)
      expect(blobs.has(`raw/mail_recent.${fp}.json`)).toBe(false)
    })

    it("reports non-Error failures", async () => {
      const { store } = await seed()
      ;(store as unknown as { container: FakeContainerClient }).container.listError = "boom"
      await expect(store.sweepOrphanedEncryptedRaw({ now })).rejects.toBe("boom")
    })
  })

  it("keeps the committed winner when best-effort loser raw cleanup fails", async () => {
    const serviceClient = new FakeBlobServiceClient()
    serviceClient.container.messageUploadBarrierSize = 2
    serviceClient.container.rawDeleteFailureError = new Error("synthetic raw cleanup failure")
    const store = new AzureBlobMailroomStore({
      serviceClient: serviceClient as unknown as BlobServiceClient,
      containerName: "mailroom",
    })
    const firstProvision = provisionMailboxRegistry({ agentId: "slugger" })
    const secondProvision = provisionMailboxRegistry({ agentId: "slugger" })
    const first = resolveMailAddress(firstProvision.registry, "slugger@ouro.bot")
    const second = resolveMailAddress(secondProvision.registry, "slugger@ouro.bot")
    if (!first || !second) throw new Error("expected slugger mailboxes")
    const envelope = { mailFrom: "owner@example.test", rcptTo: ["slugger@ouro.bot"] }
    const rawMime = Buffer.from("From: Ari <owner@example.test>\r\nTo: slugger@ouro.bot\r\nSubject: Cleanup proof\r\n\r\nHello.\r\n")

    const results = await Promise.all([
      store.putRawMessage({ resolved: first, envelope, rawMime }),
      store.putRawMessage({ resolved: second, envelope, rawMime }),
    ])

    expect(results.map((result) => result.created).sort()).toEqual([false, true])
    expect(results[0]?.message).toEqual(results[1]?.message)
  })

  it("keeps the committed winner when loser cleanup reports a non-Error failure", async () => {
    const serviceClient = new FakeBlobServiceClient()
    serviceClient.container.messageUploadBarrierSize = 2
    serviceClient.container.rawDeleteFailureError = "synthetic string cleanup failure"
    const store = new AzureBlobMailroomStore({
      serviceClient: serviceClient as unknown as BlobServiceClient,
      containerName: "mailroom",
    })
    const firstProvision = provisionMailboxRegistry({ agentId: "slugger" })
    const secondProvision = provisionMailboxRegistry({ agentId: "slugger" })
    const first = resolveMailAddress(firstProvision.registry, "slugger@ouro.bot")
    const second = resolveMailAddress(secondProvision.registry, "slugger@ouro.bot")
    if (!first || !second) throw new Error("expected slugger mailboxes")
    const envelope = { mailFrom: "owner@example.test", rcptTo: ["slugger@ouro.bot"] }
    const rawMime = Buffer.from("From: Ari <owner@example.test>\r\nTo: slugger@ouro.bot\r\nSubject: String cleanup proof\r\n\r\nHello.\r\n")

    const results = await Promise.all([
      store.putRawMessage({ resolved: first, envelope, rawMime }),
      store.putRawMessage({ resolved: second, envelope, rawMime }),
    ])

    expect(results.map((result) => result.created).sort()).toEqual([false, true])
  })

  it("does not delete a shared winner raw path for concurrent identical-key ingests", async () => {
    const serviceClient = new FakeBlobServiceClient()
    serviceClient.container.messageUploadBarrierSize = 2
    const store = new AzureBlobMailroomStore({
      serviceClient: serviceClient as unknown as BlobServiceClient,
      containerName: "mailroom",
    })
    const provision = provisionMailboxRegistry({ agentId: "slugger" })
    const resolved = resolveMailAddress(provision.registry, "slugger@ouro.bot")
    if (!resolved) throw new Error("expected slugger mailbox")
    const envelope = { mailFrom: "owner@example.test", rcptTo: ["slugger@ouro.bot"] }
    const rawMime = Buffer.from("From: Ari <owner@example.test>\r\nTo: slugger@ouro.bot\r\nSubject: Shared raw proof\r\n\r\nHello.\r\n")

    const results = await Promise.all([
      store.putRawMessage({ resolved, envelope, rawMime }),
      store.putRawMessage({ resolved, envelope, rawMime }),
    ])

    expect(results.map((result) => result.created).sort()).toEqual([false, true])
    const winner = results[0]?.message
    if (!winner) throw new Error("expected winner")
    expect(serviceClient.container.blobs.get(winner.rawObject)?.deletes).toBe(0)
    expect((await store.readRawMime(winner, provision.keys))?.toString("utf-8")).toContain("Shared raw proof")
  })

  it("stores one destination-owned record per valid recipient of a shared SMTP envelope", async () => {
    const serviceClient = new FakeBlobServiceClient()
    const store = new AzureBlobMailroomStore({
      serviceClient: serviceClient as unknown as BlobServiceClient,
      containerName: "mailroom",
    })
    const slugger = provisionMailboxRegistry({ agentId: "slugger" })
    const other = provisionMailboxRegistry({ agentId: "other" })
    const registry = {
      schemaVersion: 1 as const,
      domain: "ouro.bot",
      mailboxes: [...slugger.registry.mailboxes, ...other.registry.mailboxes],
    }
    const envelope = {
      mailFrom: "owner@example.test",
      rcptTo: ["slugger@ouro.bot", "other@ouro.bot"],
    }
    const rawMime = Buffer.from("From: Ari <owner@example.test>\r\nTo: slugger@ouro.bot, other@ouro.bot\r\nSubject: Shared delivery\r\n\r\nHello both.\r\n")

    const ingested = await ingestRawMailToStore({ registry, store, envelope, rawMime })

    expect(ingested.rejectedRecipients).toEqual([])
    expect(ingested.accepted.map((message) => message.agentId)).toEqual(["slugger", "other"])
    expect(new Set(ingested.accepted.map((message) => message.id)).size).toBe(2)
    for (const message of ingested.accepted) {
      expect(JSON.parse(serviceClient.container.blobs.get(`messages/${message.id}.json`)?.data?.toString("utf-8") ?? "null"))
        .toEqual(expect.objectContaining({ id: message.id, agentId: message.agentId, recipient: message.recipient }))
    }
  })

  it("fails closed when a conditional-create winner belongs to another destination", async () => {
    const serviceClient = new FakeBlobServiceClient()
    const store = new AzureBlobMailroomStore({
      serviceClient: serviceClient as unknown as BlobServiceClient,
      containerName: "mailroom",
    })
    const slugger = provisionMailboxRegistry({ agentId: "slugger" })
    const other = provisionMailboxRegistry({ agentId: "other" })
    const resolved = resolveMailAddress(slugger.registry, "slugger@ouro.bot")
    const foreignResolved = resolveMailAddress(other.registry, "other@ouro.bot")
    if (!resolved || !foreignResolved) throw new Error("expected both mailboxes")
    const envelope = { mailFrom: "owner@example.test", rcptTo: ["slugger@ouro.bot"] }
    const rawMime = Buffer.from("From: Ari <owner@example.test>\r\nTo: slugger@ouro.bot\r\nSubject: Foreign winner\r\n\r\nHello.\r\n")
    const target = await buildEncryptedStoredMailMessage({ resolved, envelope, rawMime })
    const foreign = await buildEncryptedStoredMailMessage({ resolved: foreignResolved, envelope, rawMime })
    serviceClient.container.blobs.set(`messages/${target.message.id}.json`, {
      data: Buffer.from(`${JSON.stringify({ ...foreign.message, id: target.message.id })}\n`),
      downloads: 0,
      uploads: 0,
      deletes: 0,
      existsFalseRemaining: 1,
    })

    await expect(store.putRawMessage({ resolved, envelope, rawMime })).rejects.toThrow(/different resolved destination/i)
    expect([...serviceClient.container.blobs.keys()].some((name) => name.startsWith("message-index/other/"))).toBe(false)

    const sequentialService = new FakeBlobServiceClient()
    const sequentialStore = new AzureBlobMailroomStore({
      serviceClient: sequentialService as unknown as BlobServiceClient,
      containerName: "mailroom",
    })
    sequentialService.container.blobs.set(`messages/${target.message.id}.json`, {
      data: Buffer.from(`${JSON.stringify({ ...foreign.message, id: target.message.id })}\n`),
      downloads: 0,
      uploads: 0,
      deletes: 0,
    })
    await expect(sequentialStore.putRawMessage({ resolved, envelope, rawMime })).rejects.toThrow(/different resolved destination/i)
  })

  it("rejects malformed sequential and conditional winners before indexing or loser cleanup", async () => {
    const provision = provisionMailboxRegistry({ agentId: "slugger" })
    const resolved = resolveMailAddress(provision.registry, "slugger@ouro.bot")
    if (!resolved) throw new Error("expected slugger mailbox")
    const envelope = { mailFrom: "owner@example.test", rcptTo: ["slugger@ouro.bot"] }
    const rawMime = Buffer.from("From: Ari <owner@example.test>\r\nTo: slugger@ouro.bot\r\nSubject: Invalid winner\r\n\r\nHello.\r\n")
    const built = await buildEncryptedStoredMailMessage({ resolved, envelope, rawMime })
    const invalidWinners: Array<{ label: string; message: unknown }> = [
      { label: "non-object", message: "not-an-object" },
      { label: "wrong schema", message: { ...built.message, schemaVersion: 2 } },
      { label: "wrong id", message: { ...built.message, id: "mail_wrong_id" } },
      { label: "missing agent", message: { ...built.message, agentId: undefined } },
      { label: "missing mailbox", message: { ...built.message, mailboxId: undefined } },
      { label: "missing recipient", message: { ...built.message, recipient: undefined } },
      {
        label: "plaintext body",
        message: { ...built.message, bodyForm: "plaintext", private: { subject: "not encrypted" }, privateEnvelope: undefined },
      },
      { label: "mixed encrypted body", message: { ...built.message, private: { subject: "unexpected plaintext" } } },
      { label: "missing encrypted payload", message: { ...built.message, privateEnvelope: undefined } },
      {
        label: "wrong payload algorithm",
        message: { ...built.message, privateEnvelope: { ...built.message.privateEnvelope, algorithm: "plaintext" } },
      },
      ...(["keyId", "wrappedKey", "iv", "authTag", "ciphertext"] as const).map((field) => ({
        label: `empty encrypted ${field}`,
        message: { ...built.message, privateEnvelope: { ...built.message.privateEnvelope, [field]: "" } },
      })),
      {
        label: "foreign raw reference",
        message: { ...built.message, rawObject: `raw/other.${"a".repeat(64)}.json` },
      },
      { label: "invalid raw digest", message: { ...built.message, rawSha256: "not-a-digest" } },
      { label: "non-numeric raw size", message: { ...built.message, rawSize: "86" } },
      { label: "fractional raw size", message: { ...built.message, rawSize: 1.5 } },
      { label: "negative raw size", message: { ...built.message, rawSize: -1 } },
    ]

    for (const invalid of invalidWinners) {
      const sequentialService = new FakeBlobServiceClient()
      const sequentialStore = new AzureBlobMailroomStore({
        serviceClient: sequentialService as unknown as BlobServiceClient,
        containerName: "mailroom",
      })
      sequentialService.container.blobs.set(`messages/${built.message.id}.json`, {
        data: Buffer.from(`${JSON.stringify(invalid.message)}\n`),
        downloads: 0,
        uploads: 0,
        deletes: 0,
      })

      await expect(sequentialStore.putRawMessage({ resolved, envelope, rawMime }), invalid.label)
        .rejects.toThrow(/committed message .* invalid/i)
      expect([...sequentialService.container.blobs.keys()].some((name) => name.startsWith("message-index/"))).toBe(false)

      const conditionalService = new FakeBlobServiceClient()
      const conditionalStore = new AzureBlobMailroomStore({
        serviceClient: conditionalService as unknown as BlobServiceClient,
        containerName: "mailroom",
      })
      conditionalService.container.blobs.set(`messages/${built.message.id}.json`, {
        data: Buffer.from(`${JSON.stringify(invalid.message)}\n`),
        downloads: 0,
        uploads: 0,
        deletes: 0,
        existsFalseRemaining: 1,
      })

      await expect(conditionalStore.putRawMessage({ resolved, envelope, rawMime }), invalid.label)
        .rejects.toThrow(/committed winner .* invalid/i)
      expect(conditionalService.container.blobs.get(built.message.rawObject)?.data).toBeDefined()
      expect(conditionalService.container.blobs.get(built.message.rawObject)?.deletes).toBe(0)
      expect([...conditionalService.container.blobs.keys()].some((name) => name.startsWith("message-index/"))).toBe(false)
    }
  })

  it("fails when a conditional-create winner cannot be read and propagates non-412 upload errors", async () => {
    const unreadableService = new FakeBlobServiceClient()
    const unreadableStore = new AzureBlobMailroomStore({
      serviceClient: unreadableService as unknown as BlobServiceClient,
      containerName: "mailroom",
    })
    const provision = provisionMailboxRegistry({ agentId: "slugger" })
    const resolved = resolveMailAddress(provision.registry, "slugger@ouro.bot")
    if (!resolved) throw new Error("expected slugger mailbox")
    const envelope = { mailFrom: "owner@example.test", rcptTo: ["slugger@ouro.bot"] }
    const rawMime = Buffer.from("From: Ari <owner@example.test>\r\nTo: slugger@ouro.bot\r\nSubject: Unreadable winner\r\n\r\nHello.\r\n")
    const built = await buildEncryptedStoredMailMessage({ resolved, envelope, rawMime })
    unreadableService.container.blobs.set(`messages/${built.message.id}.json`, {
      data: Buffer.from(`${JSON.stringify(built.message)}\n`),
      downloads: 0,
      uploads: 0,
      deletes: 0,
      existsFalseRemaining: 1,
      downloadFailuresRemaining: 2,
      downloadFailureMessage: "socket closed early",
    })

    await expect(unreadableStore.putRawMessage({ resolved, envelope, rawMime })).rejects.toThrow(/committed winner/i)

    const stringFailureService = new FakeBlobServiceClient()
    const stringFailureStore = new AzureBlobMailroomStore({
      serviceClient: stringFailureService as unknown as BlobServiceClient,
      containerName: "mailroom",
    })
    stringFailureService.container.blobs.set(`messages/${built.message.id}.json`, {
      data: Buffer.from(`${JSON.stringify(built.message)}\n`),
      downloads: 0,
      uploads: 0,
      deletes: 0,
      existsFalseRemaining: 1,
      downloadFailuresRemaining: 2,
      downloadFailureError: "socket closed early",
    })
    await expect(stringFailureStore.putRawMessage({ resolved, envelope, rawMime })).rejects.toThrow(/committed winner/i)

    const existenceFailureService = new FakeBlobServiceClient()
    const existenceFailureStore = new AzureBlobMailroomStore({
      serviceClient: existenceFailureService as unknown as BlobServiceClient,
      containerName: "mailroom",
    })
    existenceFailureService.container.blobs.set(`messages/${built.message.id}.json`, {
      data: Buffer.from(`${JSON.stringify(built.message)}\n`),
      downloads: 0,
      uploads: 0,
      deletes: 0,
      existsFalseRemaining: 1,
      existsFailureError: "winner existence probe exploded",
    })
    await expect(existenceFailureStore.putRawMessage({ resolved, envelope, rawMime }))
      .rejects.toThrow(/committed winner .* winner existence probe exploded/i)

    const absentService = new FakeBlobServiceClient()
    const absentStore = new AzureBlobMailroomStore({
      serviceClient: absentService as unknown as BlobServiceClient,
      containerName: "mailroom",
    })
    absentService.container.blobs.set(`messages/${built.message.id}.json`, {
      downloads: 0,
      uploads: 0,
      deletes: 0,
      uploadFailureError: { statusCode: 412 },
    })
    await expect(absentStore.putRawMessage({ resolved, envelope, rawMime })).rejects.toThrow(/message blob is absent/i)

    const failedService = new FakeBlobServiceClient()
    const failedStore = new AzureBlobMailroomStore({
      serviceClient: failedService as unknown as BlobServiceClient,
      containerName: "mailroom",
    })
    failedService.container.blobs.set(`messages/${built.message.id}.json`, {
      downloads: 0,
      uploads: 0,
      deletes: 0,
      uploadFailureError: Object.assign(new Error("storage unavailable"), { statusCode: 503 }),
    })
    await expect(failedStore.putRawMessage({ resolved, envelope, rawMime })).rejects.toMatchObject({
      message: "storage unavailable",
      statusCode: 503,
    })
  })

  it("preserves committed body and raw metadata across placement rewrites", async () => {
    const serviceClient = new FakeBlobServiceClient()
    const store = new AzureBlobMailroomStore({
      serviceClient: serviceClient as unknown as BlobServiceClient,
      containerName: "mailroom",
    })
    const { registry } = provisionMailboxRegistry({ agentId: "slugger" })
    const resolved = resolveMailAddress(registry, "slugger@ouro.bot")
    if (!resolved) throw new Error("expected slugger mailbox")
    const created = await store.putRawMessage({
      resolved,
      envelope: { mailFrom: "owner@example.test", rcptTo: ["slugger@ouro.bot"] },
      rawMime: Buffer.from("From: Ari <owner@example.test>\r\nTo: slugger@ouro.bot\r\nSubject: Placement proof\r\n\r\nHello.\r\n"),
    })
    if (created.message.bodyForm !== "encrypted") throw new Error("expected encrypted message")

    const updated = await store.updateMessagePlacement(created.message.id, "imbox")

    expect(updated).toEqual(expect.objectContaining({
      id: created.message.id,
      placement: "imbox",
      bodyForm: created.message.bodyForm,
      privateEnvelope: created.message.privateEnvelope,
      rawObject: created.message.rawObject,
    }))
  })

  it("stores encrypted raw mail, metadata, and access logs in blob-shaped storage", async () => {
    const serviceClient = new FakeBlobServiceClient()
    const store = new AzureBlobMailroomStore({
      serviceClient: serviceClient as unknown as BlobServiceClient,
      containerName: "mailroom",
    })
    const { registry, keys } = provisionMailboxRegistry({ agentId: "slugger" })
    const resolved = resolveMailAddress(registry, "slugger@ouro.bot")
    if (!resolved) throw new Error("expected slugger mailbox")

    const created = await store.putRawMessage({
      resolved,
      envelope: {
        mailFrom: "owner@example.test",
        rcptTo: ["slugger@ouro.bot"],
      },
      rawMime: Buffer.from("From: Ari <owner@example.test>\r\nTo: slugger@ouro.bot\r\nSubject: Blob proof\r\n\r\nHello from Blob.\r\n"),
      receivedAt: new Date("2024-01-01T00:00:00Z"),
    })
    expect(created.created).toBe(true)
    expect(serviceClient.container.blobs.get(`messages/${created.message.id}.json`)?.data).toBeDefined()
    expect(serviceClient.container.blobs.get(created.message.rawObject)?.data).toBeDefined()
    expect([...serviceClient.container.blobs.keys()].some((name) => {
      return name.startsWith("message-index/slugger/") && name.endsWith(`__${created.message.id}.json`)
    })).toBe(true)
    for (const name of [...serviceClient.container.blobs.keys()]) {
      if (name.startsWith("message-index/slugger/") && name.endsWith(`__${created.message.id}.json`)) {
        serviceClient.container.blobs.delete(name)
      }
    }

    const duplicate = await store.putRawMessage({
      resolved,
      envelope: {
        mailFrom: "owner@example.test",
        rcptTo: ["slugger@ouro.bot"],
      },
      rawMime: Buffer.from("From: Ari <owner@example.test>\r\nTo: slugger@ouro.bot\r\nSubject: Blob proof\r\n\r\nHello from Blob.\r\n"),
      receivedAt: new Date("2024-01-01T00:00:00Z"),
    })
    expect(duplicate.created).toBe(false)
    expect([...serviceClient.container.blobs.keys()].some((name) => {
      return name.startsWith("message-index/slugger/") && name.endsWith(`__${created.message.id}.json`)
    })).toBe(true)

    const duplicateState = serviceClient.container.blobs.get(`messages/${created.message.id}.json`)
    if (!duplicateState) throw new Error("expected duplicate blob state")
    duplicateState.downloadFailuresRemaining = 1
    duplicateState.downloadFailureMessage = "socket closed early"
    const duplicateAfterRetry = await store.putRawMessage({
      resolved,
      envelope: {
        mailFrom: "owner@example.test",
        rcptTo: ["slugger@ouro.bot"],
      },
      rawMime: Buffer.from("From: Ari <owner@example.test>\r\nTo: slugger@ouro.bot\r\nSubject: Blob proof\r\n\r\nHello from Blob.\r\n"),
      receivedAt: new Date("2024-01-01T00:00:00Z"),
    })
    expect(duplicateAfterRetry.created).toBe(false)
    expect(duplicateAfterRetry.message.id).toBe(created.message.id)
    expect(duplicateState.downloads).toBe(3)

    const second = await store.putRawMessage({
      resolved,
      envelope: {
        mailFrom: "later@example.com",
        rcptTo: ["slugger@ouro.bot"],
      },
      rawMime: Buffer.from("From: Later <later@example.com>\r\nTo: slugger@ouro.bot\r\nSubject: Later blob\r\n\r\nHello later.\r\n"),
      receivedAt: new Date("2024-01-02T00:00:00Z"),
    })
    const imbox = await store.putRawMessage({
      resolved,
      envelope: {
        mailFrom: "known@example.com",
        rcptTo: ["slugger@ouro.bot"],
      },
      rawMime: Buffer.from("From: Known <known@example.com>\r\nTo: slugger@ouro.bot\r\nSubject: Known blob\r\n\r\nAlready screened.\r\n"),
      classification: {
        placement: "imbox",
        candidate: false,
        trustReason: "known sender proof",
      },
      receivedAt: new Date("2024-01-03T00:00:00Z"),
    })
    expect(imbox.message.placement).toBe("imbox")

    serviceClient.container.blobs.set("messages/null.json", {
      data: Buffer.from("null\n"),
      downloads: 0,
      uploads: 0,
      deletes: 0,
    })
    const listed = await store.listMessages({ agentId: "slugger", placement: "screener", limit: 10 })
    expect(listed.map((message) => message.id)).toEqual([second.message.id, created.message.id])
    expect(decryptMessages(listed, keys).map((message) => message.private.subject)).toEqual(["Later blob", "Blob proof"])
    expect(decryptBlobMessages(listed, keys)).toHaveLength(2)
    serviceClient.container.blobs.set("candidates/null.json", {
      data: Buffer.from("null\n"),
      downloads: 0,
      uploads: 0,
      deletes: 0,
    })
    expect(await store.listScreenerCandidates({ agentId: "slugger" })).toHaveLength(2)
    const candidates = await store.listScreenerCandidates({ agentId: "slugger", status: "pending", placement: "screener", limit: 1 })
    expect(candidates).toEqual([
      expect.objectContaining({ messageId: second.message.id, senderEmail: "later@example.com" }),
    ])
    const updatedCandidate = await store.updateScreenerCandidate({
      ...candidates[0],
      status: "discarded",
      placement: "discarded",
      resolvedByDecisionId: "decision_blob",
    })
    expect(updatedCandidate.status).toBe("discarded")
    expect(await store.listScreenerCandidates({ agentId: "slugger", status: "discarded", placement: "discarded" })).toEqual([
      expect.objectContaining({ id: candidates[0].id, resolvedByDecisionId: "decision_blob" }),
    ])
	    expect(await store.listScreenerCandidates({ agentId: "nobody" })).toEqual([])
	    expect(await store.getMessage(created.message.id)).toEqual(expect.objectContaining({ id: created.message.id }))
	    expect(await store.getIndexedMessageById(created.message.id)).toEqual(expect.objectContaining({ id: created.message.id }))
	    expect(await store.getIndexedMessageById("missing")).toBeNull()
	    duplicateState.downloadFailuresRemaining = 1
	    duplicateState.downloadFailureError = { statusCode: 404 }
	    expect(await store.getIndexedMessageById(created.message.id)).toBeNull()
	    duplicateState.downloadFailuresRemaining = 1
	    duplicateState.downloadFailureError = "BlobNotFound: vanished"
	    expect(await store.getIndexedMessageById(created.message.id)).toBeNull()
	    duplicateState.downloadFailureError = undefined
	    duplicateState.downloadFailuresRemaining = 1
	    duplicateState.downloadFailureMessage = "socket closed early"
	    expect(await store.getIndexedMessageById(created.message.id)).toEqual(expect.objectContaining({ id: created.message.id }))
	    duplicateState.downloadFailuresRemaining = 1
	    duplicateState.downloadFailureMessage = "permission denied"
	    await expect(store.getIndexedMessageById(created.message.id)).rejects.toThrow(/permission denied/)
	    expect(await store.getMessage("missing")).toBeNull()
	    expect(await store.updateMessagePlacement("missing", "discarded")).toBeNull()
    expect(await store.updateMessagePlacement(created.message.id, "imbox")).toEqual(expect.objectContaining({
      id: created.message.id,
      placement: "imbox",
    }))
    expect((await store.listMessages({ agentId: "slugger", placement: "imbox" })).map((message) => message.id)).toContain(created.message.id)
    expect((await store.listMessages({ agentId: "slugger", placement: "screener" })).map((message) => message.id)).not.toContain(created.message.id)
    if (created.message.bodyForm !== "encrypted") throw new Error("expected encrypted blob-store message")
    expect(await store.readEncryptedRawPayload(created.message)).toEqual(expect.objectContaining({
      algorithm: "RSA-OAEP-SHA256+A256GCM",
    }))
    // Encrypted round-trip: readRawMime decrypts with the private key.
    const recoveredMime = await store.readRawMime(created.message, keys)
    expect(recoveredMime).not.toBeNull()
    expect(recoveredMime!.toString("utf-8")).toContain("Blob proof")
    // Missing raw blob → readRawMime returns null.
    const phantomMessage = { ...created.message, rawObject: "raw/missing.json" }
    expect(await store.readRawMime(phantomMessage, keys)).toBeNull()
    expect(await store.listAccessLog("nobody")).toEqual([])

    serviceClient.container.blobs.set("access-log/slugger.jsonl", {
      data: Buffer.from("{not json"),
      downloads: 0,
      uploads: 0,
      deletes: 0,
    })
    await store.recordAccess({
      agentId: "slugger",
      messageId: created.message.id,
      tool: "mail_body",
      reason: "blob store proof",
    })
    await store.recordAccess({
      agentId: "slugger",
      tool: "mail_recent",
      reason: "blob mailbox overview",
    })
    expect(await store.listAccessLog("slugger")).toEqual([
      expect.objectContaining({ tool: "mail_body", reason: "blob store proof" }),
      expect.objectContaining({ tool: "mail_recent", reason: "blob mailbox overview" }),
    ])

    serviceClient.container.blobs.set("decisions/slugger.json", {
      data: Buffer.from("{not json"),
      downloads: 0,
      uploads: 0,
      deletes: 0,
    })
    const decision = await store.recordMailDecision({
      agentId: "slugger",
      messageId: created.message.id,
      action: "discard",
      actor: { kind: "human", friendId: "ari", trustLevel: "family", channel: "cli" },
      reason: "blob decision proof",
      previousPlacement: "screener",
      nextPlacement: "discarded",
    })
    expect(decision).toEqual(expect.objectContaining({ action: "discard", reason: "blob decision proof" }))
    expect(await store.listMailDecisions("slugger")).toEqual([
      expect.objectContaining({ id: decision.id, action: "discard" }),
    ])
    await store.recordMailDecision({
      id: "decision_blob_restore",
      createdAt: "2026-04-21T00:00:00.000Z",
      agentId: "slugger",
      messageId: created.message.id,
      action: "restore",
      actor: { kind: "agent", agentId: "slugger" },
      reason: "blob existing decisions proof",
      previousPlacement: "discarded",
      nextPlacement: "imbox",
    })
    expect(await store.listMailDecisions("slugger")).toHaveLength(2)
    expect(await store.listMailDecisions("nobody")).toEqual([])

    await store.upsertMailOutbound({
      schemaVersion: 1,
      id: "draft_blob",
      agentId: "slugger",
      status: "draft",
      from: "slugger@ouro.bot",
      to: ["ari@example.com"],
      cc: [],
      bcc: [],
      subject: "Blob draft",
      text: "Hello from outbound blob storage.",
      actor: { kind: "agent", agentId: "slugger" },
      reason: "blob outbound proof",
      createdAt: "2026-04-21T00:00:00.000Z",
      updatedAt: "2026-04-21T00:00:00.000Z",
    })
    await store.upsertMailOutbound({
      schemaVersion: 1,
      id: "draft_blob_later",
      agentId: "slugger",
      status: "draft",
      from: "slugger@ouro.bot",
      to: ["ari@example.com"],
      cc: [],
      bcc: [],
      subject: "Later blob draft",
      text: "A later outbound record.",
      actor: { kind: "agent", agentId: "slugger" },
      reason: "blob outbound sort proof",
      createdAt: "2026-04-21T00:01:00.000Z",
      updatedAt: "2026-04-21T00:01:00.000Z",
    })
    await store.upsertMailOutbound({
      schemaVersion: 1,
      id: "draft_other_agent",
      agentId: "other",
      status: "draft",
      from: "other@ouro.bot",
      to: ["ari@example.com"],
      cc: [],
      bcc: [],
      subject: "Other agent",
      text: "Filtered out.",
      actor: { kind: "agent", agentId: "other" },
      reason: "filter proof",
      createdAt: "2026-04-21T00:02:00.000Z",
      updatedAt: "2026-04-21T00:02:00.000Z",
    })
    serviceClient.container.blobs.set("outbound/null.json", {
      data: Buffer.from("null\n"),
      downloads: 0,
      uploads: 0,
      deletes: 0,
    })
    expect(await store.getMailOutbound("draft_blob")).toEqual(expect.objectContaining({
      id: "draft_blob",
      status: "draft",
    }))
    expect(await store.getMailOutbound("missing")).toBeNull()
    expect(await store.listMailOutbound("slugger")).toEqual([
      expect.objectContaining({ id: "draft_blob_later", subject: "Later blob draft" }),
      expect.objectContaining({ id: "draft_blob", subject: "Blob draft" }),
    ])
    // Caps the result count when a limit is passed — the Mailbox tab pulls
    // a bounded recent-outbound slice rather than the whole history, which is
    // what fixed the loading-spinner hang for large mailboxes.
    expect(await store.listMailOutbound("slugger", { limit: 1 })).toEqual([
      expect.objectContaining({ id: "draft_blob_later", subject: "Later blob draft" }),
    ])
  })

  it("fails closed when an existing committed message remains unreadable", async () => {
    const serviceClient = new FakeBlobServiceClient()
    const store = new AzureBlobMailroomStore({
      serviceClient: serviceClient as unknown as BlobServiceClient,
      containerName: "mailroom",
    })
    const { registry } = provisionMailboxRegistry({ agentId: "slugger" })
    const resolved = resolveMailAddress(registry, "slugger@ouro.bot")
    if (!resolved) throw new Error("expected slugger mailbox")

    const created = await store.putRawMessage({
      resolved,
      envelope: {
        mailFrom: "owner@example.test",
        rcptTo: ["slugger@ouro.bot"],
      },
      rawMime: Buffer.from("From: Ari <owner@example.test>\r\nTo: slugger@ouro.bot\r\nSubject: Blob proof\r\n\r\nHello from Blob.\r\n"),
      receivedAt: new Date("2024-01-01T00:00:00Z"),
    })

    for (const name of [...serviceClient.container.blobs.keys()]) {
      if (name.startsWith("message-index/slugger/") && name.endsWith(`__${created.message.id}.json`)) {
        serviceClient.container.blobs.delete(name)
      }
    }
    resetBlobCounters(serviceClient.container)

    const duplicateState = serviceClient.container.blobs.get(`messages/${created.message.id}.json`)
    if (!duplicateState) throw new Error("expected duplicate blob state")
    duplicateState.downloadFailuresRemaining = 4
    duplicateState.downloadFailureMessage = "download messages/existing.json timed out after 60000ms"

    await expect(store.putRawMessage({
      resolved,
      envelope: {
        mailFrom: "owner@example.test",
        rcptTo: ["slugger@ouro.bot"],
      },
      rawMime: Buffer.from("From: Ari <owner@example.test>\r\nTo: slugger@ouro.bot\r\nSubject: Blob proof\r\n\r\nHello from Blob.\r\n"),
      receivedAt: new Date("2024-01-01T00:00:00Z"),
    })).rejects.toThrow(/committed message .* could not be read/i)
    expect(duplicateState.downloads).toBe(2)
    expect([...serviceClient.container.blobs.keys()].some((name) => {
      return name.startsWith("message-index/slugger/") && name.endsWith(`__${created.message.id}.json`)
    })).toBe(false)
  })

  it("still throws when an existing duplicate blob fails with a non-retryable read error", async () => {
    const serviceClient = new FakeBlobServiceClient()
    const store = new AzureBlobMailroomStore({
      serviceClient: serviceClient as unknown as BlobServiceClient,
      containerName: "mailroom",
    })
    const { registry } = provisionMailboxRegistry({ agentId: "slugger" })
    const resolved = resolveMailAddress(registry, "slugger@ouro.bot")
    if (!resolved) throw new Error("expected slugger mailbox")

    const created = await store.putRawMessage({
      resolved,
      envelope: {
        mailFrom: "owner@example.test",
        rcptTo: ["slugger@ouro.bot"],
      },
      rawMime: Buffer.from("From: Ari <owner@example.test>\r\nTo: slugger@ouro.bot\r\nSubject: Blob proof\r\n\r\nHello from Blob.\r\n"),
      receivedAt: new Date("2024-01-01T00:00:00Z"),
    })

    const duplicateState = serviceClient.container.blobs.get(`messages/${created.message.id}.json`)
    if (!duplicateState) throw new Error("expected duplicate blob state")
    duplicateState.downloadFailuresRemaining = 1
    duplicateState.downloadFailureMessage = "permission denied"

    await expect(store.putRawMessage({
      resolved,
      envelope: {
        mailFrom: "owner@example.test",
        rcptTo: ["slugger@ouro.bot"],
      },
      rawMime: Buffer.from("From: Ari <owner@example.test>\r\nTo: slugger@ouro.bot\r\nSubject: Blob proof\r\n\r\nHello from Blob.\r\n"),
      receivedAt: new Date("2024-01-01T00:00:00Z"),
    })).rejects.toThrow("permission denied")
    expect(duplicateState.downloads).toBe(1)
  })

  it("fails closed when the initial committed-message existence probe is unreadable", async () => {
    const serviceClient = new FakeBlobServiceClient()
    const store = new AzureBlobMailroomStore({
      serviceClient: serviceClient as unknown as BlobServiceClient,
      containerName: "mailroom",
    })
    const { registry } = provisionMailboxRegistry({ agentId: "slugger" })
    const resolved = resolveMailAddress(registry, "slugger@ouro.bot")
    if (!resolved) throw new Error("expected slugger mailbox")

    const created = await store.putRawMessage({
      resolved,
      envelope: {
        mailFrom: "owner@example.test",
        rcptTo: ["slugger@ouro.bot"],
      },
      rawMime: Buffer.from("From: Ari <owner@example.test>\r\nTo: slugger@ouro.bot\r\nSubject: Blob proof\r\n\r\nHello from Blob.\r\n"),
      receivedAt: new Date("2024-01-01T00:00:00Z"),
    })

    const originalGetBlockBlobClient = serviceClient.container.getBlockBlobClient.bind(serviceClient.container)
    let existsCalls = 0
    serviceClient.container.getBlockBlobClient = ((name: string) => {
      const blob = originalGetBlockBlobClient(name)
      if (name !== `messages/${created.message.id}.json`) return blob
      return {
        ...blob,
        name,
        exists: async () => {
          existsCalls += 1
          if (existsCalls === 1) throw "socket closed early"
          return true
        },
        downloadToBuffer: blob.downloadToBuffer.bind(blob),
      }
    }) as typeof serviceClient.container.getBlockBlobClient

    await expect(store.putRawMessage({
      resolved,
      envelope: {
        mailFrom: "owner@example.test",
        rcptTo: ["slugger@ouro.bot"],
      },
      rawMime: Buffer.from("From: Ari <owner@example.test>\r\nTo: slugger@ouro.bot\r\nSubject: Blob proof\r\n\r\nHello from Blob.\r\n"),
      receivedAt: new Date("2024-01-01T00:00:00Z"),
    })).rejects.toThrow(/committed message .* could not be read: socket closed early/i)
    expect(existsCalls).toBe(1)
  })

  it("still throws retryable duplicate read errors when confirming blob existence also fails", async () => {
    const serviceClient = new FakeBlobServiceClient()
    const store = new AzureBlobMailroomStore({
      serviceClient: serviceClient as unknown as BlobServiceClient,
      containerName: "mailroom",
    })
    const { registry } = provisionMailboxRegistry({ agentId: "slugger" })
    const resolved = resolveMailAddress(registry, "slugger@ouro.bot")
    if (!resolved) throw new Error("expected slugger mailbox")

    const created = await store.putRawMessage({
      resolved,
      envelope: {
        mailFrom: "owner@example.test",
        rcptTo: ["slugger@ouro.bot"],
      },
      rawMime: Buffer.from("From: Ari <owner@example.test>\r\nTo: slugger@ouro.bot\r\nSubject: Blob proof\r\n\r\nHello from Blob.\r\n"),
      receivedAt: new Date("2024-01-01T00:00:00Z"),
    })

    const originalGetBlockBlobClient = serviceClient.container.getBlockBlobClient.bind(serviceClient.container)
    let existsCalls = 0
    serviceClient.container.getBlockBlobClient = ((name: string) => {
      const blob = originalGetBlockBlobClient(name)
      if (name !== `messages/${created.message.id}.json`) return blob
      return {
        ...blob,
        name,
        exists: async () => {
          existsCalls += 1
          if (existsCalls === 1) return true
          throw new Error("existence probe timed out")
        },
        downloadToBuffer: async () => {
          throw new Error("socket closed early")
        },
      }
    }) as typeof serviceClient.container.getBlockBlobClient

    await expect(store.putRawMessage({
      resolved,
      envelope: {
        mailFrom: "owner@example.test",
        rcptTo: ["slugger@ouro.bot"],
      },
      rawMime: Buffer.from("From: Ari <owner@example.test>\r\nTo: slugger@ouro.bot\r\nSubject: Blob proof\r\n\r\nHello from Blob.\r\n"),
      receivedAt: new Date("2024-01-01T00:00:00Z"),
    })).rejects.toThrow("socket closed early")
    expect(existsCalls).toBe(1)
  })

  it("lists recent hosted mail by walking message indexes instead of downloading the whole mailbox", async () => {
    const serviceClient = new FakeBlobServiceClient()
    const store = new AzureBlobMailroomStore({
      serviceClient: serviceClient as unknown as BlobServiceClient,
      containerName: "mailroom",
    })
    const { registry, keys } = provisionMailboxRegistry({ agentId: "slugger" })
    const resolved = resolveMailAddress(registry, "slugger@ouro.bot")
    if (!resolved) throw new Error("expected slugger mailbox")

    for (let index = 0; index < 8; index += 1) {
      const day = `${index + 1}`.padStart(2, "0")
      await store.putRawMessage({
        resolved,
        envelope: {
          mailFrom: `sender-${index}@example.com`,
          rcptTo: ["slugger@ouro.bot"],
        },
        rawMime: Buffer.from(
          `From: Sender ${index} <sender-${index}@example.com>\r\nTo: slugger@ouro.bot\r\nSubject: Indexed ${index}\r\n\r\nHello ${index}.\r\n`,
        ),
        receivedAt: new Date(`2024-01-${day}T00:00:00Z`),
      })
    }

    resetBlobCounters(serviceClient.container)
    const listed = await store.listMessages({ agentId: "slugger", limit: 3 })
    expect(decryptMessages(listed, keys).map((message) => message.private.subject)).toEqual([
      "Indexed 7",
      "Indexed 6",
      "Indexed 5",
    ])
    expect(totalDownloads(serviceClient.container, "message-index/")).toBe(0)
    expect(totalDownloads(serviceClient.container, "messages/")).toBe(3)
  })

  it("limits indexed hosted message downloads to the configured concurrency", async () => {
    const serviceClient = new FakeBlobServiceClient()
    const store = new AzureBlobMailroomStore({
      serviceClient: serviceClient as unknown as BlobServiceClient,
      containerName: "mailroom",
      messageFetchConcurrency: 2,
    })
    const { registry } = provisionMailboxRegistry({ agentId: "slugger" })
    const resolved = resolveMailAddress(registry, "slugger@ouro.bot")
    if (!resolved) throw new Error("expected slugger mailbox")

    for (let index = 0; index < 5; index += 1) {
      const created = await store.putRawMessage({
        resolved,
        envelope: {
          mailFrom: `slow-${index}@example.com`,
          rcptTo: ["slugger@ouro.bot"],
        },
        rawMime: Buffer.from(
          `From: Slow ${index} <slow-${index}@example.com>\r\nTo: slugger@ouro.bot\r\nSubject: Slow ${index}\r\n\r\nHello ${index}.\r\n`,
        ),
        receivedAt: new Date(`2024-01-${String(index + 1).padStart(2, "0")}T00:00:00Z`),
      })
      const blobState = serviceClient.container.blobs.get(`messages/${created.message.id}.json`)
      if (!blobState) throw new Error("expected stored message blob")
      blobState.downloadDelayMs = 10
    }

    await store.listMessages({ agentId: "slugger", limit: 5 })
    expect(serviceClient.container.maxConcurrentDownloads).toBeLessThanOrEqual(2)
  })

  it("falls back to default hosted message fetch concurrency when options are non-positive", async () => {
    const serviceClient = new FakeBlobServiceClient()
    const store = new AzureBlobMailroomStore({
      serviceClient: serviceClient as unknown as BlobServiceClient,
      containerName: "mailroom",
      messageFetchConcurrency: 0,
    })
    const { registry, keys } = provisionMailboxRegistry({ agentId: "slugger" })
    const resolved = resolveMailAddress(registry, "slugger@ouro.bot")
    if (!resolved) throw new Error("expected slugger mailbox")

    await store.putRawMessage({
      resolved,
      envelope: {
        mailFrom: "fallback@example.com",
        rcptTo: ["slugger@ouro.bot"],
      },
      rawMime: Buffer.from("From: Fallback <fallback@example.com>\r\nTo: slugger@ouro.bot\r\nSubject: Fallback fetch\r\n\r\nHello.\r\n"),
      receivedAt: new Date("2024-02-01T00:00:00Z"),
    })

    const listed = await store.listMessages({ agentId: "slugger", limit: 1 })
    expect(decryptMessages(listed, keys).map((message) => message.private.subject)).toEqual(["Fallback fetch"])
  })

  it("backfills missing hosted message indexes for legacy mailboxes", async () => {
    const serviceClient = new FakeBlobServiceClient()
    const store = new AzureBlobMailroomStore({
      serviceClient: serviceClient as unknown as BlobServiceClient,
      containerName: "mailroom",
    })
    const { registry, keys } = provisionMailboxRegistry({ agentId: "slugger" })
    const resolved = resolveMailAddress(registry, "slugger@ouro.bot")
    if (!resolved) throw new Error("expected slugger mailbox")

    for (let index = 0; index < 3; index += 1) {
      const day = `${index + 1}`.padStart(2, "0")
      await store.putRawMessage({
        resolved,
        envelope: {
          mailFrom: `legacy-${index}@example.com`,
          rcptTo: ["slugger@ouro.bot"],
        },
        rawMime: Buffer.from(
          `From: Legacy ${index} <legacy-${index}@example.com>\r\nTo: slugger@ouro.bot\r\nSubject: Legacy ${index}\r\n\r\nHello ${index}.\r\n`,
        ),
        receivedAt: new Date(`2024-02-${day}T00:00:00Z`),
      })
    }

    for (const name of [...serviceClient.container.blobs.keys()]) {
      if (name.startsWith("message-index/")) {
        serviceClient.container.blobs.delete(name)
      }
    }

    const legacyPass = await store.listMessages({ agentId: "slugger", limit: 2 })
    expect(decryptMessages(legacyPass, keys).map((message) => message.private.subject)).toEqual([
      "Legacy 2",
      "Legacy 1",
    ])
    expect([...serviceClient.container.blobs.keys()].some((name) => name.startsWith("message-index/slugger/"))).toBe(false)

    await store.backfillMessageIndexes("slugger")
    expect([...serviceClient.container.blobs.keys()].some((name) => name.startsWith("message-index/slugger/"))).toBe(true)

    resetBlobCounters(serviceClient.container)
    const secondPass = await store.listMessages({ agentId: "slugger", limit: 1 })
    expect(decryptMessages(secondPass, keys).map((message) => message.private.subject)).toEqual(["Legacy 2"])
    expect(totalDownloads(serviceClient.container, "messages/")).toBe(1)
  })

  it("fails hosted index backfill with a timeout instead of waiting forever on stalled blobs", async () => {
    const serviceClient = new FakeBlobServiceClient()
    const store = new AzureBlobMailroomStore({
      serviceClient: serviceClient as unknown as BlobServiceClient,
      containerName: "mailroom",
      blobOperationTimeoutMs: 5,
      backfillConcurrency: 1,
    })
    const { registry } = provisionMailboxRegistry({ agentId: "slugger" })
    const resolved = resolveMailAddress(registry, "slugger@ouro.bot")
    if (!resolved) throw new Error("expected slugger mailbox")

    for (let index = 0; index < 2; index += 1) {
      await store.putRawMessage({
        resolved,
        envelope: {
          mailFrom: `legacy-timeout-${index}@example.com`,
          rcptTo: ["slugger@ouro.bot"],
        },
        rawMime: Buffer.from(
          `From: Legacy Timeout ${index} <legacy-timeout-${index}@example.com>\r\nTo: slugger@ouro.bot\r\nSubject: Legacy timeout ${index}\r\n\r\nHello ${index}.\r\n`,
        ),
        receivedAt: new Date(`2024-03-${String(index + 1).padStart(2, "0")}T00:00:00Z`),
      })
    }

    for (const name of [...serviceClient.container.blobs.keys()]) {
      if (name.startsWith("message-index/")) {
        serviceClient.container.blobs.delete(name)
      }
    }

    const messageBlobNames = [...serviceClient.container.blobs.keys()].filter((name) => name.startsWith("messages/")).sort()
    const stalledBlob = messageBlobNames[1]
    if (!stalledBlob) throw new Error("expected stalled message blob")
    const stalledState = serviceClient.container.blobs.get(stalledBlob)
    if (!stalledState) throw new Error("expected stalled message blob state")
    stalledState.stall = true

    await expect(store.backfillMessageIndexes("slugger")).rejects.toThrow(
      `first failure(s): download ${stalledBlob} timed out after 5ms`,
    )
    expect([...serviceClient.container.blobs.keys()].filter((name) => name.startsWith("message-index/slugger/"))).toHaveLength(1)
  })

  it("uses manual abort timers and fallback blob labels when hosted download timeouts cannot use AbortSignal.timeout", async () => {
    const originalTimeout = AbortSignal.timeout
    Object.defineProperty(AbortSignal, "timeout", { value: undefined, configurable: true })
    try {
      const serviceClient = new FakeBlobServiceClient()
      const originalGetBlockBlobClient = serviceClient.container.getBlockBlobClient.bind(serviceClient.container)
      serviceClient.container.getBlockBlobClient = ((name: string) => {
        const client = originalGetBlockBlobClient(name)
        if (name !== "messages/stalled.json") return client
        return {
          name: "   ",
          exists: () => client.exists(),
          downloadToBuffer: (offset?: number, count?: number, options?: { abortSignal?: AbortSignal }) => {
            return client.downloadToBuffer(offset, count, options)
          },
          uploadData: (data: Buffer, options?: { abortSignal?: AbortSignal }) => client.uploadData(data, options),
          deleteIfExists: () => client.deleteIfExists(),
        }
      }) as typeof serviceClient.container.getBlockBlobClient

      serviceClient.container.blobs.set("messages/stalled.json", {
        data: Buffer.from("{}\n"),
        downloads: 0,
        uploads: 0,
        deletes: 0,
        stall: true,
      })
      const store = new AzureBlobMailroomStore({
        serviceClient: serviceClient as unknown as BlobServiceClient,
        containerName: "mailroom",
        blobOperationTimeoutMs: 5,
      })

      await expect(store.getMessage("stalled")).rejects.toThrow("download <unknown-blob> timed out after 5ms")
    } finally {
      Object.defineProperty(AbortSignal, "timeout", { value: originalTimeout, configurable: true })
    }
  })

  it("normalizes aborted hosted upload failures during backfill", async () => {
    const serviceClient = new FakeBlobServiceClient()
    const store = new AzureBlobMailroomStore({
      serviceClient: serviceClient as unknown as BlobServiceClient,
      containerName: "mailroom",
      blobOperationTimeoutMs: 5,
    })
    const { registry } = provisionMailboxRegistry({ agentId: "slugger" })
    const resolved = resolveMailAddress(registry, "slugger@ouro.bot")
    if (!resolved) throw new Error("expected slugger mailbox")

    const created = await store.putRawMessage({
      resolved,
      envelope: {
        mailFrom: "upload-timeout@example.com",
        rcptTo: ["slugger@ouro.bot"],
      },
      rawMime: Buffer.from("From: Upload Timeout <upload-timeout@example.com>\r\nTo: slugger@ouro.bot\r\nSubject: Upload timeout\r\n\r\nHello.\r\n"),
      receivedAt: new Date("2024-03-04T00:00:00Z"),
    })

    const indexBlobName = [...serviceClient.container.blobs.keys()].find((name) => {
      return name.startsWith("message-index/slugger/") && name.endsWith(`__${created.message.id}.json`)
    })
    if (!indexBlobName) throw new Error("expected hosted index blob")

    for (const name of [...serviceClient.container.blobs.keys()]) {
      if (name.startsWith("message-index/")) {
        serviceClient.container.blobs.delete(name)
      }
    }

    const originalGetBlockBlobClient = serviceClient.container.getBlockBlobClient.bind(serviceClient.container)
    serviceClient.container.getBlockBlobClient = ((name: string) => {
      if (name !== indexBlobName) return originalGetBlockBlobClient(name)
      return {
        name,
        exists: async () => false,
        downloadToBuffer: async () => Buffer.from(""),
        uploadData: async () => {
          throw new Error("upload aborted by upstream")
        },
        deleteIfExists: async () => false,
      }
    }) as typeof serviceClient.container.getBlockBlobClient

    await expect(store.backfillMessageIndexes("slugger")).rejects.toThrow(
      `first failure(s): upload ${indexBlobName} timed out after 5ms`,
    )
  })

  it("records non-Error hosted blob client failures during backfill", async () => {
    const serviceClient = new FakeBlobServiceClient()
    const store = new AzureBlobMailroomStore({
      serviceClient: serviceClient as unknown as BlobServiceClient,
      containerName: "mailroom",
    })
    const { registry } = provisionMailboxRegistry({ agentId: "slugger" })
    const resolved = resolveMailAddress(registry, "slugger@ouro.bot")
    if (!resolved) throw new Error("expected slugger mailbox")

    const created = await store.putRawMessage({
      resolved,
      envelope: {
        mailFrom: "string-failure@example.com",
        rcptTo: ["slugger@ouro.bot"],
      },
      rawMime: Buffer.from("From: String Failure <string-failure@example.com>\r\nTo: slugger@ouro.bot\r\nSubject: String failure\r\n\r\nHello.\r\n"),
      receivedAt: new Date("2024-03-05T00:00:00Z"),
    })

    for (const name of [...serviceClient.container.blobs.keys()]) {
      if (name.startsWith("message-index/")) {
        serviceClient.container.blobs.delete(name)
      }
    }

    const messageBlobName = `messages/${created.message.id}.json`
    const originalGetBlockBlobClient = serviceClient.container.getBlockBlobClient.bind(serviceClient.container)
    serviceClient.container.getBlockBlobClient = ((name: string) => {
      if (name === messageBlobName) throw "blob client string failure"
      return originalGetBlockBlobClient(name)
    }) as typeof serviceClient.container.getBlockBlobClient

    await expect(store.backfillMessageIndexes("slugger")).rejects.toThrow(
      "first failure(s): blob client string failure",
    )
  })

  it("normalizes non-Error hosted download failures", async () => {
    const serviceClient = new FakeBlobServiceClient()
    const originalGetBlockBlobClient = serviceClient.container.getBlockBlobClient.bind(serviceClient.container)
    serviceClient.container.getBlockBlobClient = ((name: string) => {
      if (name !== "messages/non-error.json") return originalGetBlockBlobClient(name)
      return {
        name,
        exists: async () => true,
        downloadToBuffer: async () => {
          throw "socket closed early"
        },
        uploadData: async () => undefined,
        deleteIfExists: async () => false,
      }
    }) as typeof serviceClient.container.getBlockBlobClient

    const store = new AzureBlobMailroomStore({
      serviceClient: serviceClient as unknown as BlobServiceClient,
      containerName: "mailroom",
    })

    await expect(store.getMessage("non-error")).rejects.toThrow(
      "download messages/non-error.json failed: socket closed early",
    )
  })

  it("indexes native mail with the no-source token and skips retired delegated and malformed hosted records", async () => {
    const serviceClient = new FakeBlobServiceClient()
    const store = new AzureBlobMailroomStore({
      serviceClient: serviceClient as unknown as BlobServiceClient,
      containerName: "mailroom",
    })
    const { registry, keys } = provisionMailboxRegistry({ agentId: "slugger" })
    const resolved = resolveMailAddress(registry, "slugger@ouro.bot")
    if (!resolved) throw new Error("expected native mailbox")

    serviceClient.container.blobs.set("messages/mail_retired_delegated.json", {
      data: Buffer.from(JSON.stringify({
        id: "mail_retired_delegated",
        agentId: "slugger",
        compartmentKind: "delegated",
        placement: "imbox",
        receivedAt: "2024-05-01T00:00:00.000Z",
      })),
      downloads: 0,
      uploads: 0,
      deletes: 0,
    })
    expect(await store.getMessage("mail_retired_delegated")).toBeNull()
    expect(await store.listMessages({ agentId: "slugger" })).toEqual([])

    const native = await store.putRawMessage({
      resolved,
      envelope: {
        mailFrom: "friend@example.com",
        rcptTo: ["slugger@ouro.bot"],
      },
      rawMime: Buffer.from(
        "From: Friend <friend@example.com>\r\nTo: slugger@ouro.bot\r\nSubject: Native indexed\r\n\r\nHello native.\r\n",
      ),
      classification: {
        placement: "imbox",
        trustReason: "native proof",
        candidate: false,
      },
      receivedAt: new Date("2024-04-01T00:00:00Z"),
    })

    const nativeIndexName = [...serviceClient.container.blobs.keys()].find((name) => {
      return name.startsWith("message-index/slugger/") && name.endsWith(`__${native.message.id}.json`)
    })
    expect(nativeIndexName).toContain("__native__imbox__~__")

    serviceClient.container.blobs.set("message-index/slugger/8295932799999__delegated__imbox__hey__mail_retired_delegated.json", {
      data: Buffer.from("{}\n"),
      downloads: 0,
      uploads: 0,
      deletes: 0,
    })
    serviceClient.container.blobs.set("message-index/slugger/not-json.txt", {
      data: Buffer.from("{}\n"),
      downloads: 0,
      uploads: 0,
      deletes: 0,
    })
    serviceClient.container.blobs.set("message-index/slugger/0000000000000__other__imbox__~__bad-compartment.json", {
      data: Buffer.from("{}\n"),
      downloads: 0,
      uploads: 0,
      deletes: 0,
    })
    serviceClient.container.blobs.set("message-index/slugger/short.json", {
      data: Buffer.from("{}\n"),
      downloads: 0,
      uploads: 0,
      deletes: 0,
    })
    serviceClient.container.blobs.set("message-index/slugger/nested/extra.json", {
      data: Buffer.from("{}\n"),
      downloads: 0,
      uploads: 0,
      deletes: 0,
    })
    serviceClient.container.blobs.set("message-index/slugger/not-a-number__native__imbox__~__ghost.json", {
      data: Buffer.from("{}\n"),
      downloads: 0,
      uploads: 0,
      deletes: 0,
    })

    resetBlobCounters(serviceClient.container)
    const listed = await store.listMessages({
      agentId: "slugger",
      placement: "imbox",
      limit: 5,
    })

    expect(decryptMessages(listed, keys).map((message) => message.private.subject)).toEqual(["Native indexed"])
    expect(totalDownloads(serviceClient.container, "messages/")).toBe(1)
  })

  it("backfills legacy hosted indexes even when stored timestamps are malformed", async () => {
    const serviceClient = new FakeBlobServiceClient()
    const store = new AzureBlobMailroomStore({
      serviceClient: serviceClient as unknown as BlobServiceClient,
      containerName: "mailroom",
    })
    const { registry } = provisionMailboxRegistry({ agentId: "slugger" })
    const resolved = resolveMailAddress(registry, "slugger@ouro.bot")
    if (!resolved) throw new Error("expected slugger mailbox")

    const created = await store.putRawMessage({
      resolved,
      envelope: {
        mailFrom: "legacy@example.com",
        rcptTo: ["slugger@ouro.bot"],
      },
      rawMime: Buffer.from("From: Legacy <legacy@example.com>\r\nTo: slugger@ouro.bot\r\nSubject: Legacy invalid date\r\n\r\nHello.\r\n"),
      receivedAt: new Date("2024-04-02T00:00:00Z"),
    })

    for (const name of [...serviceClient.container.blobs.keys()]) {
      if (name.startsWith("message-index/")) {
        serviceClient.container.blobs.delete(name)
      }
    }

    const messageBlob = serviceClient.container.blobs.get(`messages/${created.message.id}.json`)
    if (!messageBlob?.data) throw new Error("expected stored message blob")
    const stored = JSON.parse(messageBlob.data.toString("utf-8")) as StoredMailMessage
    serviceClient.container.blobs.set(`messages/${created.message.id}.json`, {
      data: Buffer.from(`${JSON.stringify({ ...stored, receivedAt: "not-a-date" }, null, 2)}\n`),
      downloads: messageBlob.downloads,
      uploads: messageBlob.uploads,
      deletes: messageBlob.deletes,
    })

    expect(await store.backfillMessageIndexes("slugger")).toBe(1)
    expect([...serviceClient.container.blobs.keys()]).toContain(
      `message-index/slugger/9999999999999__native__screener__~__${created.message.id}.json`,
    )
  })

  it("keeps hosted blob ingestion from writing local mail-search cache unless configured", async () => {
    const originalHome = process.env.HOME
    const homeRoot = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-blob-store-home-"))
    const cacheRoot = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-blob-store-cache-"))
    try {
      process.env.HOME = homeRoot
      const { registry } = provisionMailboxRegistry({ agentId: "other" })
      const resolved = resolveMailAddress(registry, "other@ouro.bot")
      if (!resolved) throw new Error("expected other mailbox")

      const store = new AzureBlobMailroomStore({
        serviceClient: new FakeBlobServiceClient() as unknown as BlobServiceClient,
        containerName: "mailroom",
      })
      await store.putRawMessage({
        resolved,
        envelope: { mailFrom: "third@example.com", rcptTo: ["other@ouro.bot"] },
        rawMime: Buffer.from("From: Third <third@example.com>\r\nTo: other@ouro.bot\r\nSubject: Other\r\n\r\nHello three.\r\n"),
        receivedAt: new Date("2024-03-03T00:00:00Z"),
      })
      expect(fs.existsSync(path.join(homeRoot, "AgentBundles", "other.ouro"))).toBe(false)

      const cacheOptions = {
        cacheDirForAgent: (agentId: string) => path.join(cacheRoot, agentId),
      }
      const cachedStore = new AzureBlobMailroomStore({
        serviceClient: new FakeBlobServiceClient() as unknown as BlobServiceClient,
        containerName: "mailroom",
        mailSearchCache: cacheOptions,
      })
      const cached = await cachedStore.putRawMessage({
        resolved,
        envelope: { mailFrom: "third@example.com", rcptTo: ["other@ouro.bot"] },
        rawMime: Buffer.from("From: Third <third@example.com>\r\nTo: other@ouro.bot\r\nSubject: Other\r\n\r\nHello three.\r\n"),
        classification: { placement: "screener", trustReason: "new", candidate: true },
        receivedAt: new Date("2024-03-03T00:00:00Z"),
      })
      expect(searchMailSearchCache({ agentId: "other" }, cacheOptions)).toEqual([
        expect.objectContaining({ messageId: cached.message.id, placement: "screener" }),
      ])

      await cachedStore.updateMessagePlacement(cached.message.id, "imbox")
      expect(searchMailSearchCache({ agentId: "other", placement: "imbox" }, cacheOptions)).toHaveLength(1)
    } finally {
      resetMailSearchCacheForTests()
      if (originalHome === undefined) delete process.env.HOME
      else process.env.HOME = originalHome
      fs.rmSync(homeRoot, { recursive: true, force: true })
      fs.rmSync(cacheRoot, { recursive: true, force: true })
    }
  })

  it("exercises legacy scan and explicit index maintenance helpers for hosted stores", async () => {
    const serviceClient = new FakeBlobServiceClient()
    const store = new AzureBlobMailroomStore({
      serviceClient: serviceClient as unknown as BlobServiceClient,
      containerName: "mailroom",
    })
    const { registry } = provisionMailboxRegistry({ agentId: "slugger" })
    const resolved = resolveMailAddress(registry, "slugger@ouro.bot")
    if (!resolved) throw new Error("expected slugger mailbox")
    const otherRegistry = provisionMailboxRegistry({ agentId: "other" }).registry
    const otherResolved = resolveMailAddress(otherRegistry, "other@ouro.bot")
    if (!otherResolved) throw new Error("expected other mailbox")

    const first = await store.putRawMessage({
      resolved,
      envelope: { mailFrom: "first@example.com", rcptTo: ["slugger@ouro.bot"] },
      rawMime: Buffer.from("From: First <first@example.com>\r\nTo: slugger@ouro.bot\r\nSubject: First\r\n\r\nHello one.\r\n"),
      classification: { placement: "imbox", trustReason: "trusted", candidate: false },
      receivedAt: new Date("2024-03-01T00:00:00Z"),
    })
    const second = await store.putRawMessage({
      resolved,
      envelope: { mailFrom: "second@example.com", rcptTo: ["slugger@ouro.bot"] },
      rawMime: Buffer.from("From: Second <second@example.com>\r\nTo: slugger@ouro.bot\r\nSubject: Second\r\n\r\nHello two.\r\n"),
      classification: { placement: "screener", trustReason: "new", candidate: true },
      receivedAt: new Date("2024-03-02T00:00:00Z"),
    })
    await store.putRawMessage({
      resolved: otherResolved,
      envelope: { mailFrom: "third@example.com", rcptTo: ["other@ouro.bot"] },
      rawMime: Buffer.from("From: Third <third@example.com>\r\nTo: other@ouro.bot\r\nSubject: Other\r\n\r\nHello three.\r\n"),
      classification: { placement: "imbox", trustReason: "trusted", candidate: false },
      receivedAt: new Date("2024-03-03T00:00:00Z"),
    })

    serviceClient.container.blobs.set("messages/null.json", {
      data: Buffer.from("null\n"),
      downloads: 0,
      uploads: 0,
      deletes: 0,
    })
    for (const name of [...serviceClient.container.blobs.keys()]) {
      if (name.startsWith("message-index/")) {
        serviceClient.container.blobs.delete(name)
      }
    }

    const legacy = await (store as any).listMessagesLegacy({ agentId: "slugger" })
    expect(legacy.map((message: StoredMailMessage) => message.id)).toEqual([second.message.id, first.message.id])

    const indexed = await store.backfillMessageIndexes("slugger")
    expect(indexed).toBe(2)
    expect([...serviceClient.container.blobs.keys()].some((name) => name.startsWith("message-index/other/"))).toBe(false)
    expect(await store.backfillMessageIndexes()).toBe(3)

    await (store as any).removeMessageIndex(second.message)
    expect([...serviceClient.container.blobs.keys()].some((name) => {
      return name.startsWith("message-index/slugger/") && name.endsWith(`__${second.message.id}.json`)
    })).toBe(false)
  })
})
