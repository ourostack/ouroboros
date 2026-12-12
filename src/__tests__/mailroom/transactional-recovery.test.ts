import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { afterEach, describe, expect, it } from "vitest"
import type { BlobServiceClient } from "@azure/storage-blob"
import {
  buildEncryptedStoredMailMessage,
  encryptForMailKey,
  provisionMailboxRegistry,
  resolveMailAddress,
  type EncryptedPayload,
  type MailDecisionActor,
  type MailScreenerCandidate,
  type StoredMailMessageEncrypted,
} from "../../mailroom/core"
import {
  AzureBlobMailroomStore,
  type MailMutationTransactionRecord,
  type MailPlacementRecord,
} from "../../mailroom/blob-store"
import { FileMailroomStore, decryptMessages } from "../../mailroom/file-store"
import {
  decisionIntentMatches,
  isEncryptedPayload,
  isValidMailPlacement,
  parseMailIngestTransaction,
  parseMailMutationTransaction,
  parseMailPlacementRecord,
  validateStoredEncryptedMessage,
} from "../../mailroom/ingest-recovery"
import { applyMailDecision } from "../../mailroom/policy"
import {
  resetMailSearchCacheForTests,
  searchMailSearchCache,
  type MailSearchCacheOptions,
} from "../../mailroom/search-cache"

interface TxBlobEntry {
  data?: Buffer
  etag?: string
  version: number
  uploads: number
  downloads: number
  deletes: number
  lastModified?: Date
}

type BlobHook = (name: string, context: { data?: Buffer; options?: { conditions?: { ifNoneMatch?: string; ifMatch?: string } } }) => Promise<void> | void

class TransactionalFakeBlockBlobClient {
  constructor(private readonly container: TransactionalFakeContainerClient, readonly name: string) {}

  private entry(): TxBlobEntry {
    const existing = this.container.blobs.get(this.name)
    if (existing) return existing
    const created: TxBlobEntry = { version: 0, uploads: 0, downloads: 0, deletes: 0 }
    this.container.blobs.set(this.name, created)
    return created
  }

  async exists(): Promise<boolean> {
    return this.entry().data !== undefined
  }

  async getProperties(): Promise<{ etag?: string; contentLength?: number }> {
    await this.container.beforeGetProperties?.(this.name, {})
    const entry = this.entry()
    if (entry.data === undefined) {
      throw Object.assign(new Error(`BlobNotFound: ${this.name}`), { statusCode: 404 })
    }
    return { etag: entry.etag, contentLength: entry.data.byteLength }
  }

  async downloadToBuffer(): Promise<Buffer> {
    await this.container.beforeDownload?.(this.name, {})
    const entry = this.entry()
    entry.downloads += 1
    if (entry.data === undefined) {
      throw Object.assign(new Error(`BlobNotFound: ${this.name}`), { statusCode: 404 })
    }
    return Buffer.from(entry.data)
  }

  async uploadData(data: Buffer, options?: {
    abortSignal?: AbortSignal
    conditions?: { ifNoneMatch?: string; ifMatch?: string }
  }): Promise<void> {
    await this.container.beforeUpload?.(this.name, { data, options })
    const entry = this.entry()
    entry.uploads += 1
    if (options?.conditions?.ifNoneMatch === "*" && entry.data !== undefined) {
      throw Object.assign(new Error("The specified condition was not met."), { statusCode: 412, code: "ConditionNotMet" })
    }
    if (options?.conditions?.ifMatch !== undefined && entry.etag !== options.conditions.ifMatch) {
      throw Object.assign(new Error("The specified condition was not met."), { statusCode: 412, code: "ConditionNotMet" })
    }
    entry.data = Buffer.from(data)
    entry.version += 1
    entry.etag = `"v${entry.version}"`
    entry.lastModified = entry.lastModified ?? new Date()
    await this.container.afterUpload?.(this.name, { data, options })
  }

  async deleteIfExists(): Promise<boolean> {
    await this.container.beforeDelete?.(this.name, {})
    const entry = this.entry()
    entry.deletes += 1
    const existed = entry.data !== undefined
    this.container.blobs.delete(this.name)
    return existed
  }
}

class TransactionalFakeContainerClient {
  readonly blobs = new Map<string, TxBlobEntry>()
  beforeUpload?: BlobHook
  afterUpload?: BlobHook
  beforeDownload?: BlobHook
  beforeDelete?: BlobHook
  beforeGetProperties?: BlobHook

  async createIfNotExists(): Promise<void> {
    return undefined
  }

  getBlockBlobClient(name: string): TransactionalFakeBlockBlobClient {
    return new TransactionalFakeBlockBlobClient(this, name)
  }

  async *listBlobsFlat(options: { prefix?: string } = {}): AsyncGenerator<{ name: string; properties: { lastModified?: Date } }> {
    for (const [name, entry] of [...this.blobs.entries()].sort((left, right) => left[0].localeCompare(right[0]))) {
      if (entry.data === undefined) continue
      if (!options.prefix || name.startsWith(options.prefix)) {
        yield { name, properties: { lastModified: entry.lastModified } }
      }
    }
  }

  setJson(name: string, value: unknown, lastModified?: Date): void {
    const existing = this.blobs.get(name)
    const version = (existing?.version ?? 0) + 1
    this.blobs.set(name, {
      data: Buffer.from(`${JSON.stringify(value, null, 2)}\n`, "utf-8"),
      etag: `"v${version}"`,
      version,
      uploads: existing?.uploads ?? 0,
      downloads: existing?.downloads ?? 0,
      deletes: existing?.deletes ?? 0,
      lastModified: lastModified ?? new Date(),
    })
  }

  readJson<T>(name: string): T | null {
    const data = this.blobs.get(name)?.data
    if (!data) return null
    return JSON.parse(data.toString("utf-8")) as T
  }

  indexNamesFor(agentId: string, messageId: string): string[] {
    return [...this.blobs.entries()]
      .filter(([name, entry]) => entry.data !== undefined && name.startsWith(`message-index/${agentId}/`) && name.endsWith(`__${messageId}.json`))
      .map(([name]) => name)
      .sort()
  }
}

class TransactionalFakeBlobServiceClient {
  readonly container = new TransactionalFakeContainerClient()
  getContainerClient(): TransactionalFakeContainerClient {
    return this.container
  }
}

const tempRoots: string[] = []

function makeCacheOptions(): { dir: string; options: MailSearchCacheOptions } {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-tx-recovery-"))
  tempRoots.push(dir)
  return {
    dir,
    options: {
      cacheDirForAgent: (agentId: string) => path.join(dir, agentId),
    },
  }
}

const familyActor: MailDecisionActor = {
  kind: "human",
  friendId: "owner-1",
  trustLevel: "family",
  channel: "cli",
}

function sampleRaw(subject: string, body = "Hello transactional mail."): Buffer {
  return Buffer.from(`From: Sender <sender@example.test>\r\nTo: agent-alpha@ouro.bot\r\nSubject: ${subject}\r\n\r\n${body}\r\n`)
}

afterEach(() => {
  resetMailSearchCacheForTests()
  for (const dir of tempRoots.splice(0)) {
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

describe("mailroom transactional multi-surface recovery (#897)", () => {
  it("converges on retry after forced failures at decision-written and decision-pending boundaries", async () => {
    const service = new TransactionalFakeBlobServiceClient()
    const { options: cacheOptions } = makeCacheOptions()
    const store = new AzureBlobMailroomStore({
      serviceClient: service as unknown as BlobServiceClient,
      containerName: "mailroom",
      mailSearchCache: cacheOptions,
    })
    const { registry } = provisionMailboxRegistry({ agentId: "agent-alpha" })
    const resolved = resolveMailAddress(registry, "agent-alpha@ouro.bot")!
    const envelope = { mailFrom: "sender@example.test", rcptTo: ["agent-alpha@ouro.bot"] }
    const rawMime = sampleRaw("Decision boundary")

    const { message } = await store.putRawMessage({
      resolved,
      envelope,
      rawMime,
      receivedAt: new Date("2026-08-20T00:00:00.000Z"),
    })
    const originalBody = service.container.readJson<StoredMailMessageEncrypted>(`messages/${message.id}.json`)!

    // Force failure right after decision-written (when placement blob upload is attempted).
    let failPlacement = true
    service.container.beforeUpload = (name) => {
      if (failPlacement && name === `placements/${message.id}.json`) {
        failPlacement = false
        throw new Error("forced failure after decision-written")
      }
    }

    await expect(applyMailDecision({
      store,
      agentId: "agent-alpha",
      messageId: message.id,
      action: "allow-sender",
      actor: familyActor,
      reason: "family approved sender",
      now: new Date("2026-08-20T00:01:00.000Z"),
    })).rejects.toThrow("forced failure after decision-written")

    // Verify intermediate durable crash state at decision-written.
    const txAfterCrash = service.container.readJson<MailMutationTransactionRecord>(`transactions/${message.id}.mutation.json`)
    expect(txAfterCrash?.stage).toBe("decision-written")
    expect(await store.listMailDecisions("agent-alpha")).toHaveLength(1)
    expect((await store.getMessage(message.id))?.placement).toBe("screener")
    expect(service.container.indexNamesFor("agent-alpha", message.id)).toEqual([
      expect.stringContaining("__native__screener__~__"),
    ])
    expect((await store.listScreenerCandidates({ agentId: "agent-alpha" }))[0]?.status).toBe("pending")

    // Retry with the same decision intent (even at a later wall clock time) converges without duplicating decision.
    const retried = await applyMailDecision({
      store,
      agentId: "agent-alpha",
      messageId: message.id,
      action: "allow-sender",
      actor: familyActor,
      reason: "family approved sender",
      now: new Date("2026-08-20T00:02:00.000Z"),
    })

    expect(retried.id).toBe(txAfterCrash?.decision?.id)
    expect(await store.listMailDecisions("agent-alpha")).toHaveLength(1)
    expect(service.container.readJson<MailPlacementRecord>(`placements/${message.id}.json`)).toEqual(expect.objectContaining({
      placement: "imbox",
      revision: 1,
      decisionId: retried.id,
    }))
    const afterMessage = await store.getMessage(message.id)
    expect(afterMessage).toEqual({ ...originalBody, placement: "imbox" })
    expect(service.container.indexNamesFor("agent-alpha", message.id)).toEqual([
      expect.stringContaining("__native__imbox__~__"),
    ])
    expect(searchMailSearchCache({ agentId: "agent-alpha", placement: "imbox" }, cacheOptions)).toHaveLength(1)
    expect((await store.listScreenerCandidates({ agentId: "agent-alpha" }))[0]).toEqual(expect.objectContaining({
      status: "allowed",
      placement: "imbox",
      resolvedByDecisionId: retried.id,
    }))
    expect(service.container.readJson(`transactions/${message.id}.mutation.json`)).toBeNull()

    // Explicit decisionId retry after full convergence is an idempotent no-op.
    const afterConverged = await applyMailDecision({
      store,
      agentId: "agent-alpha",
      messageId: message.id,
      action: "allow-sender",
      actor: familyActor,
      reason: "family approved sender",
      decisionId: retried.id,
    })
    expect(afterConverged.id).toBe(retried.id)
    expect(await store.listMailDecisions("agent-alpha")).toHaveLength(1)

    // Crash at decision-pending (after decisions blob written, before mutation tx advances to decision-written).
    let failMutationStageUpdate = true
    let sawDecisionWrite = false
    service.container.afterUpload = (name) => {
      if (name === "decisions/agent-alpha.json") sawDecisionWrite = true
    }
    service.container.beforeUpload = (name) => {
      if (failMutationStageUpdate && sawDecisionWrite && name === `transactions/${message.id}.mutation.json`) {
        failMutationStageUpdate = false
        throw new Error("forced crash after decisions blob before stage update")
      }
    }
    await expect(applyMailDecision({
      store,
      agentId: "agent-alpha",
      messageId: message.id,
      action: "discard",
      actor: familyActor,
      reason: "discard after allow",
      decisionId: "decision_explicit_discard",
      friendId: "friend_1",
      now: new Date("2026-08-20T00:03:00.000Z"),
    })).rejects.toThrow("forced crash after decisions blob before stage update")
    service.container.afterUpload = undefined

    expect(service.container.readJson<MailMutationTransactionRecord>(`transactions/${message.id}.mutation.json`)?.stage).toBe("decision-pending")
    expect(await store.listMailDecisions("agent-alpha")).toHaveLength(2)

    // A distinct new decision arriving while an earlier decision is half-applied settles the earlier decision first!
    const restored = await applyMailDecision({
      store,
      agentId: "agent-alpha",
      messageId: message.id,
      action: "restore",
      actor: familyActor,
      reason: "restore after discard",
      now: new Date("2026-08-20T00:04:00.000Z"),
    })
    expect(restored.previousPlacement).toBe("discarded")
    expect(restored.nextPlacement).toBe("imbox")
    expect((await store.listMailDecisions("agent-alpha")).map((entry) => entry.action)).toEqual(["allow-sender", "discard", "restore"])
    expect((await store.listScreenerCandidates({ agentId: "agent-alpha" }))[0]).toEqual(expect.objectContaining({
      status: "restored",
      placement: "imbox",
      resolvedByDecisionId: restored.id,
    }))

    // Missing message rejects cleanly.
    await expect(applyMailDecision({
      store,
      agentId: "agent-alpha",
      messageId: "mail_nonexistent",
      action: "discard",
      actor: familyActor,
      reason: "missing",
    })).rejects.toThrow("No mail message mail_nonexistent for agent-alpha")
  })

  it("converges on retry after forced failures at placement-written boundary (decision and direct placement)", async () => {
    const service = new TransactionalFakeBlobServiceClient()
    const { options: cacheOptions } = makeCacheOptions()
    const store = new AzureBlobMailroomStore({
      serviceClient: service as unknown as BlobServiceClient,
      containerName: "mailroom",
      mailSearchCache: cacheOptions,
    })
    const { registry } = provisionMailboxRegistry({ agentId: "agent-alpha" })
    const resolved = resolveMailAddress(registry, "agent-alpha@ouro.bot")!
    const envelope = { mailFrom: "sender@example.test", rcptTo: ["agent-alpha@ouro.bot"] }
    const rawMime = sampleRaw("Placement written boundary")

    const { message } = await store.putRawMessage({
      resolved,
      envelope,
      rawMime,
      receivedAt: new Date("2026-08-21T00:00:00.000Z"),
    })

    // 1. Force failure right after placement-written during applyMailDecision (fail on message blob placement sync).
    let failMessageSync = true
    service.container.beforeUpload = (name) => {
      if (failMessageSync && name === `messages/${message.id}.json`) {
        failMessageSync = false
        throw new Error("forced failure after placement-written")
      }
    }

    await expect(applyMailDecision({
      store,
      agentId: "agent-alpha",
      messageId: message.id,
      action: "discard",
      actor: familyActor,
      reason: "discard placement-written proof",
      now: new Date("2026-08-21T00:01:00.000Z"),
    })).rejects.toThrow("forced failure after placement-written")

    expect(service.container.readJson<MailMutationTransactionRecord>(`transactions/${message.id}.mutation.json`)?.stage).toBe("placement-written")
    expect(service.container.readJson<MailPlacementRecord>(`placements/${message.id}.json`)).toEqual(expect.objectContaining({
      placement: "discarded",
      revision: 1,
    }))
    expect((await store.getMessage(message.id))?.placement).toBe("screener")

    // Retry converges without duplicating decision or bumping placement revision past 1.
    const decided = await applyMailDecision({
      store,
      agentId: "agent-alpha",
      messageId: message.id,
      action: "discard",
      actor: familyActor,
      reason: "discard placement-written proof",
    })
    expect(await store.listMailDecisions("agent-alpha")).toHaveLength(1)
    expect(service.container.readJson<MailPlacementRecord>(`placements/${message.id}.json`)?.revision).toBe(1)
    expect((await store.getMessage(message.id))?.placement).toBe("discarded")
    expect(service.container.indexNamesFor("agent-alpha", message.id)).toEqual([
      expect.stringContaining("__native__discarded__~__"),
    ])
    expect(searchMailSearchCache({ agentId: "agent-alpha", placement: "discarded" }, cacheOptions)).toHaveLength(1)
    expect((await store.listScreenerCandidates({ agentId: "agent-alpha" }))[0]).toEqual(expect.objectContaining({
      status: "discarded",
      placement: "discarded",
      resolvedByDecisionId: decided.id,
    }))

    // 2. Direct updateMessagePlacement: fail right after placements/<id>.json written BEFORE stage updates to placement-written.
    let sawPlacementUpload = false
    let failPlacementStage = true
    service.container.afterUpload = (name) => {
      if (name === `placements/${message.id}.json`) sawPlacementUpload = true
    }
    service.container.beforeUpload = (name) => {
      if (failPlacementStage && sawPlacementUpload && name === `transactions/${message.id}.mutation.json`) {
        failPlacementStage = false
        throw new Error("forced crash right after placements write")
      }
    }

    await expect(store.updateMessagePlacement(message.id, "imbox")).rejects.toThrow("forced crash right after placements write")
    service.container.afterUpload = undefined

    // Retry updateMessagePlacement reuses existing txId -> does NOT double-bump revision (stays 2!).
    const updated = await store.updateMessagePlacement(message.id, "imbox")
    expect(updated?.placement).toBe("imbox")
    expect(service.container.readJson<MailPlacementRecord>(`placements/${message.id}.json`)).toEqual(expect.objectContaining({
      placement: "imbox",
      revision: 2,
    }))
    expect(service.container.indexNamesFor("agent-alpha", message.id)).toEqual([
      expect.stringContaining("__native__imbox__~__"),
    ])
    // 3. Direct updateMessagePlacement crash at placement-written -> retry skips placement-pending stage!
    let failPlacementIndex = true
    service.container.beforeUpload = (name) => {
      if (failPlacementIndex && name.startsWith("message-index/agent-alpha/") && name.includes("__quarantine__")) {
        failPlacementIndex = false
        throw new Error("forced index failure after placement-written")
      }
    }
    await expect(store.updateMessagePlacement(message.id, "quarantine")).rejects.toThrow("forced index failure after placement-written")
    expect(service.container.readJson<MailMutationTransactionRecord>(`transactions/${message.id}.mutation.json`)?.stage).toBe("placement-written")

    const afterPlacementWrittenRetry = await store.updateMessagePlacement(message.id, "quarantine")
    expect(afterPlacementWrittenRetry?.placement).toBe("quarantine")
    expect(service.container.readJson<MailPlacementRecord>(`placements/${message.id}.json`)?.revision).toBe(3)
    expect(service.container.readJson(`transactions/${message.id}.mutation.json`)).toBeNull()

    // 4. Sequential placement updates also work cleanly when a blob client has no getProperties/etag helper.
    const noPropsService = new TransactionalFakeBlobServiceClient()
    const origGetClient = noPropsService.container.getBlockBlobClient.bind(noPropsService.container)
    noPropsService.container.getBlockBlobClient = ((name: string) => {
      const client = origGetClient(name)
      return {
        name: client.name,
        exists: () => client.exists(),
        downloadToBuffer: () => client.downloadToBuffer(),
        uploadData: (data: Buffer, options?: { abortSignal?: AbortSignal; conditions?: { ifNoneMatch?: string; ifMatch?: string } }) => client.uploadData(data, options),
        deleteIfExists: () => client.deleteIfExists(),
      } as unknown as TransactionalFakeBlockBlobClient
    }) as typeof noPropsService.container.getBlockBlobClient
    const noPropsStore = new AzureBlobMailroomStore({
      serviceClient: noPropsService as unknown as BlobServiceClient,
      containerName: "mailroom",
    })
    const { message: noPropsMsg } = await noPropsStore.putRawMessage({ resolved, envelope, rawMime: sampleRaw("No etag placement") })
    expect((await noPropsStore.updateMessagePlacement(noPropsMsg.id, "imbox"))?.placement).toBe("imbox")
    expect((await noPropsStore.updateMessagePlacement(noPropsMsg.id, "discarded"))?.placement).toBe("discarded")
    expect(noPropsService.container.readJson<MailPlacementRecord>(`placements/${noPropsMsg.id}.json`)?.revision).toBe(2)
  })

  it("converges on retry after forced failures at index-failed and cache-failed boundaries", async () => {
    const service = new TransactionalFakeBlobServiceClient()
    let failCacheOnce = false
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-tx-cache-fail-"))
    tempRoots.push(dir)
    const cacheOptions: MailSearchCacheOptions = {
      cacheDirForAgent: (agentId: string) => {
        if (failCacheOnce) {
          failCacheOnce = false
          throw new Error("forced cache-failed boundary")
        }
        return path.join(dir, agentId)
      },
    }
    const store = new AzureBlobMailroomStore({
      serviceClient: service as unknown as BlobServiceClient,
      containerName: "mailroom",
      mailSearchCache: cacheOptions,
    })
    const { registry, keys } = provisionMailboxRegistry({ agentId: "agent-alpha" })
    const resolved = resolveMailAddress(registry, "agent-alpha@ouro.bot")!
    const envelope = { mailFrom: "sender@example.test", rcptTo: ["agent-alpha@ouro.bot"] }

    // 1. Ingest fails at index-failed boundary -> retry converges cleanly.
    const rawIndexFail = sampleRaw("Index fail ingest")
    let failIndexOnce = true
    service.container.beforeUpload = (name) => {
      if (failIndexOnce && name.startsWith("message-index/agent-alpha/")) {
        failIndexOnce = false
        throw new Error("forced index-failed boundary")
      }
    }
    await expect(store.putRawMessage({
      resolved,
      envelope,
      rawMime: rawIndexFail,
      receivedAt: new Date("2026-08-22T00:00:00.000Z"),
    })).rejects.toThrow("forced index-failed boundary")

    const pendingIngestTxNames = [...service.container.blobs.entries()]
      .filter(([name, entry]) => entry.data !== undefined && name.endsWith(".ingest.json"))
      .map(([name]) => name)
    expect(pendingIngestTxNames).toHaveLength(1)
    const messageIdA = pendingIngestTxNames[0]!.slice("transactions/".length, -".ingest.json".length)
    const committedABeforeRetry = service.container.blobs.get(`messages/${messageIdA}.json`)?.data?.toString("utf-8")
    const rawABeforeRetry = service.container.blobs.get(
      service.container.readJson<StoredMailMessageEncrypted>(`messages/${messageIdA}.json`)!.rawObject,
    )?.data?.toString("utf-8")
    expect(service.container.indexNamesFor("agent-alpha", messageIdA)).toEqual([])

    const retriedA = await store.putRawMessage({
      resolved,
      envelope,
      rawMime: rawIndexFail,
      receivedAt: new Date("2026-08-22T00:00:00.000Z"),
    })
    expect(retriedA.created).toBe(false)
    expect(service.container.blobs.get(`messages/${messageIdA}.json`)?.data?.toString("utf-8")).toBe(committedABeforeRetry)
    expect(service.container.blobs.get(retriedA.message.rawObject)?.data?.toString("utf-8")).toBe(rawABeforeRetry)
    expect(service.container.indexNamesFor("agent-alpha", messageIdA)).toHaveLength(1)
    expect(searchMailSearchCache({ agentId: "agent-alpha" }, cacheOptions).map((doc) => doc.messageId)).toContain(messageIdA)
    expect(await store.listScreenerCandidates({ agentId: "agent-alpha" })).toHaveLength(1)
    expect(service.container.readJson(`transactions/${messageIdA}.ingest.json`)).toBeNull()

    // 2. Ingest fails at cache-failed boundary -> explicit recoverPendingTransactions converges cleanly.
    const rawCacheFail = sampleRaw("Cache fail ingest")
    failCacheOnce = true
    await expect(store.putRawMessage({
      resolved,
      envelope,
      rawMime: rawCacheFail,
      receivedAt: new Date("2026-08-22T01:00:00.000Z"),
    })).rejects.toThrow("forced cache-failed boundary")

    const pendingCacheTx = [...service.container.blobs.entries()]
      .filter(([name, entry]) => entry.data !== undefined && name.endsWith(".ingest.json"))
      .map(([name]) => name)
    expect(pendingCacheTx).toHaveLength(1)
    const messageIdB = pendingCacheTx[0]!.slice("transactions/".length, -".ingest.json".length)
    expect(searchMailSearchCache({ agentId: "agent-alpha" }, cacheOptions).map((doc) => doc.messageId)).not.toContain(messageIdB)

    // Also place a stray non-matching blob under transactions/, another agent's tx, and an uncommitted tx without message blob.
    service.container.setJson("transactions/ignored.txt", { ignored: true })
    service.container.setJson("transactions/mail_other_agent.ingest.json", { agentId: "other" })
    service.container.setJson("transactions/mail_uncommitted_z.ingest.json", { agentId: "other" })

    const sweep = await store.recoverPendingTransactions({ agentId: "agent-alpha", privateKeys: keys })
    expect(sweep).toEqual({ scanned: 3, recovered: 1, messageIds: [messageIdB] })
    expect(searchMailSearchCache({ agentId: "agent-alpha" }, cacheOptions).map((doc) => doc.messageId)).toContain(messageIdB)
    expect(service.container.readJson(`transactions/${messageIdB}.ingest.json`)).toBeNull()

    // Unfiltered recoverPendingTransactions scans multiple pending message IDs and handles uncommitted messages cleanly.
    const unfilteredSweep = await store.recoverPendingTransactions({ privateKeys: keys })
    expect(unfilteredSweep).toEqual({
      scanned: 2,
      recovered: 0,
      messageIds: ["mail_other_agent", "mail_uncommitted_z"],
    })

    // 3. Decision fails at index-failed and then cache-failed -> retry converges cleanly.
    let failDecisionIndex = true
    service.container.beforeUpload = (name) => {
      if (failDecisionIndex && name.startsWith("message-index/agent-alpha/") && name.includes("__imbox__")) {
        failDecisionIndex = false
        throw new Error("forced decision index-failed")
      }
    }
    await expect(applyMailDecision({
      store,
      agentId: "agent-alpha",
      messageId: messageIdB,
      action: "allow-sender",
      actor: familyActor,
      reason: "decision index then cache fail",
    })).rejects.toThrow("forced decision index-failed")

    failCacheOnce = true
    await expect(applyMailDecision({
      store,
      agentId: "agent-alpha",
      messageId: messageIdB,
      action: "allow-sender",
      actor: familyActor,
      reason: "decision index then cache fail",
    })).rejects.toThrow("forced cache-failed boundary")

    const convergedDecision = await applyMailDecision({
      store,
      agentId: "agent-alpha",
      messageId: messageIdB,
      action: "allow-sender",
      actor: familyActor,
      reason: "decision index then cache fail",
    })
    expect(convergedDecision.nextPlacement).toBe("imbox")
    expect(await store.listMailDecisions("agent-alpha")).toHaveLength(1)
    expect(service.container.indexNamesFor("agent-alpha", messageIdB)).toEqual([
      expect.stringContaining("__native__imbox__~__"),
    ])
    expect(searchMailSearchCache({ agentId: "agent-alpha", placement: "imbox" }, cacheOptions).map((doc) => doc.messageId)).toEqual([messageIdB])
    expect((await store.observeMessageIndexAuthority("agent-alpha")).duplicateIds).toEqual([])
  })

  it("never overwrites or resurrects existing pending or resolved candidates", async () => {
    const service = new TransactionalFakeBlobServiceClient()
    const { options: cacheOptions } = makeCacheOptions()
    const store = new AzureBlobMailroomStore({
      serviceClient: service as unknown as BlobServiceClient,
      containerName: "mailroom",
      mailSearchCache: cacheOptions,
    })
    const { registry, keys } = provisionMailboxRegistry({ agentId: "agent-alpha" })
    const resolved = resolveMailAddress(registry, "agent-alpha@ouro.bot")!
    const envelope = { mailFrom: "sender@example.test", rcptTo: ["agent-alpha@ouro.bot"] }

    // 1. Existing pending candidate with evolved state is never overwritten on retry or recovery.
    const rawPending = sampleRaw("Pending candidate safety")
    const { message: msgPending } = await store.putRawMessage({
      resolved,
      envelope,
      rawMime: rawPending,
      receivedAt: new Date("2026-08-23T00:00:00.000Z"),
    })
    const existingPending = (await store.listScreenerCandidates({ agentId: "agent-alpha" }))[0]!
    const evolvedPending: MailScreenerCandidate = {
      ...existingPending,
      messageCount: 5,
      lastSeenAt: "2026-08-23T05:00:00.000Z",
    }
    await store.updateScreenerCandidate(evolvedPending)
    // Remove index to force full recovery path on retry.
    for (const indexName of service.container.indexNamesFor("agent-alpha", msgPending.id)) {
      service.container.blobs.delete(indexName)
    }

    await store.putRawMessage({
      resolved,
      envelope,
      rawMime: rawPending,
      receivedAt: new Date("2026-08-23T09:00:00.000Z"),
    })
    await store.recoverMessage(msgPending.id, { privateKeys: keys })
    expect(service.container.readJson<MailScreenerCandidate>(`candidates/${existingPending.id}.json`)).toEqual(evolvedPending)

    // 2. Existing resolved candidate is never overwritten or resurrected by ingest retry or recovery.
    const decision = await applyMailDecision({
      store,
      agentId: "agent-alpha",
      messageId: msgPending.id,
      action: "quarantine",
      actor: familyActor,
      reason: "suspect sender",
      now: new Date("2026-08-23T06:00:00.000Z"),
    })
    const resolvedCandidate = service.container.readJson<MailScreenerCandidate>(`candidates/${existingPending.id}.json`)!
    expect(resolvedCandidate).toEqual(expect.objectContaining({
      status: "quarantined",
      placement: "quarantine",
      resolvedByDecisionId: decision.id,
    }))

    await store.putRawMessage({
      resolved,
      envelope,
      rawMime: rawPending,
      classification: { placement: "screener", candidate: true, trustReason: "retry classification" },
      receivedAt: new Date("2026-08-23T10:00:00.000Z"),
    })
    await store.recoverMessage(msgPending.id, { privateKeys: keys })
    expect(service.container.readJson<MailScreenerCandidate>(`candidates/${existingPending.id}.json`)).toEqual(resolvedCandidate)
    expect((await store.getMessage(msgPending.id))?.placement).toBe("quarantine")

    // 3. Message whose initial candidate write failed and was then moved out of screener never resurrects a pending candidate.
    const rawMoved = sampleRaw("Moved before candidate")
    let failCandidateOnce = true
    service.container.beforeUpload = (name) => {
      if (failCandidateOnce && name.startsWith("candidates/")) {
        failCandidateOnce = false
        throw new Error("forced candidate write failure")
      }
    }
    await expect(store.putRawMessage({
      resolved,
      envelope,
      rawMime: rawMoved,
      receivedAt: new Date("2026-08-23T11:00:00.000Z"),
    })).rejects.toThrow("forced candidate write failure")

    const movedTxName = [...service.container.blobs.entries()]
      .find(([name, entry]) => entry.data !== undefined && name.endsWith(".ingest.json"))![0]
    const movedId = movedTxName.slice("transactions/".length, -".ingest.json".length)
    expect(service.container.readJson(`candidates/candidate_${movedId}.json`)).toBeNull()

    await store.updateMessagePlacement(movedId, "imbox")
    await store.putRawMessage({
      resolved,
      envelope,
      rawMime: rawMoved,
      classification: { placement: "screener", candidate: true, trustReason: "stale retry" },
    })
    expect(service.container.readJson(`candidates/candidate_${movedId}.json`)).toBeNull()
    expect((await store.getMessage(movedId))?.placement).toBe("imbox")

    // 4. Concurrent 412 on candidate conditional create keeps the racing resolved candidate untouched.
    const rawRace412 = sampleRaw("Candidate 412 race")
    let injectCandidate412 = true
    service.container.beforeUpload = (name) => {
      if (injectCandidate412 && name.startsWith("candidates/")) {
        injectCandidate412 = false
        const candidateId = name.slice("candidates/".length, -".json".length)
        const messageId = candidateId.slice("candidate_".length)
        service.container.setJson(name, {
          schemaVersion: 1,
          id: candidateId,
          agentId: "agent-alpha",
          mailboxId: "mailbox_agent-alpha",
          messageId,
          senderEmail: "sender@example.test",
          senderDisplay: "sender@example.test",
          recipient: "agent-alpha@ouro.bot",
          placement: "imbox",
          status: "allowed",
          trustReason: "racing decision",
          firstSeenAt: "2026-08-23T12:00:00.000Z",
          lastSeenAt: "2026-08-23T12:00:00.000Z",
          messageCount: 1,
          resolvedByDecisionId: "decision_race_412",
        })
      }
    }
    const raced412 = await store.putRawMessage({ resolved, envelope, rawMime: rawRace412 })
    expect(service.container.readJson<MailScreenerCandidate>(`candidates/candidate_${raced412.message.id}.json`)).toEqual(
      expect.objectContaining({ status: "allowed", resolvedByDecisionId: "decision_race_412" }),
    )

    // 5. Post-create placement race deletes the stray pending candidate we just created; racing decision preserves resolved.
    const rawPostRace = sampleRaw("Post create candidate race")
    let triggerPostCreateMove = true
    service.container.afterUpload = async (name) => {
      if (triggerPostCreateMove && name.startsWith("candidates/")) {
        triggerPostCreateMove = false
        const messageId = name.slice("candidates/candidate_".length, -".json".length)
        await store.updateMessagePlacement(messageId, "imbox")
      }
    }
    const postRaced = await store.putRawMessage({ resolved, envelope, rawMime: rawPostRace })
    service.container.afterUpload = undefined
    expect(postRaced.message.placement).toBe("imbox")
    expect(service.container.readJson(`candidates/candidate_${postRaced.message.id}.json`)).toBeNull()

    // 6. Post-create in-flight decision transaction lets next pass resolve candidate instead of deleting it.
    const rawPostDecision = sampleRaw("Post create decision race")
    let triggerPostDecisionTx = true
    service.container.afterUpload = (name) => {
      if (triggerPostDecisionTx && name.startsWith("candidates/")) {
        triggerPostDecisionTx = false
        const messageId = name.slice("candidates/candidate_".length, -".json".length)
        service.container.setJson(`transactions/${messageId}.mutation.json`, {
          schemaVersion: 1,
          txId: "tx_decision_racing",
          kind: "decision",
          stage: "decision-pending",
          agentId: "agent-alpha",
          messageId,
          baseRevision: 0,
          targetPlacement: "discarded",
          targetCandidateStatus: "discarded",
          decision: {
            schemaVersion: 1,
            id: "decision_post_create_race",
            agentId: "agent-alpha",
            messageId,
            candidateId: `candidate_${messageId}`,
            action: "discard",
            actor: familyActor,
            reason: "racing decision",
            previousPlacement: "screener",
            nextPlacement: "discarded",
            createdAt: "2026-08-23T13:00:00.000Z",
          },
          updatedAt: "2026-08-23T13:00:00.000Z",
        })
      }
    }
    const postDecided = await store.putRawMessage({ resolved, envelope, rawMime: rawPostDecision })
    service.container.afterUpload = undefined
    expect(postDecided.message.placement).toBe("discarded")
    expect(service.container.readJson<MailScreenerCandidate>(`candidates/candidate_${postDecided.message.id}.json`)).toEqual(
      expect.objectContaining({ status: "discarded", placement: "discarded", resolvedByDecisionId: "decision_post_create_race" }),
    )

    // 7. Post-create race where racing decision already completed (resolved candidate + no pending mutation tx) preserves resolved candidate!
    const rawPostResolved = sampleRaw("Post create already resolved")
    let triggerCompletedDecision = true
    service.container.afterUpload = async (name) => {
      if (triggerCompletedDecision && name.startsWith("candidates/")) {
        triggerCompletedDecision = false
        const messageId = name.slice("candidates/candidate_".length, -".json".length)
        await applyMailDecision({
          store,
          agentId: "agent-alpha",
          messageId,
          action: "allow-sender",
          actor: familyActor,
          reason: "completed before post-create check",
        })
      }
    }
    const postResolved = await store.putRawMessage({ resolved, envelope, rawMime: rawPostResolved })
    service.container.afterUpload = undefined
    expect(postResolved.message.placement).toBe("imbox")
    expect(service.container.readJson<MailScreenerCandidate>(`candidates/candidate_${postResolved.message.id}.json`)).toEqual(
      expect.objectContaining({ status: "allowed", placement: "imbox" }),
    )

    // 8. Retry without candidate classification falls back to ingestTx.candidate (sequential AND 412 paths), and racing ingest tx deletion is safe.
    const rawIngestFallback = sampleRaw("Ingest tx candidate fallback")
    const builtFallback = await buildEncryptedStoredMailMessage({ resolved, envelope, rawMime: rawIngestFallback })
    service.container.setJson(builtFallback.message.rawObject, builtFallback.rawPayload)
    service.container.setJson(`messages/${builtFallback.message.id}.json`, builtFallback.message)
    service.container.setJson(`transactions/${builtFallback.message.id}.ingest.json`, {
      schemaVersion: 1,
      txId: "tx_ingest_fallback_seq",
      kind: "ingest",
      agentId: "agent-alpha",
      messageId: builtFallback.message.id,
      rawObject: builtFallback.message.rawObject,
      rawSha256: builtFallback.message.rawSha256,
      rawSize: builtFallback.message.rawSize,
      initialPlacement: "screener",
      candidate: builtFallback.candidate,
      updatedAt: "2026-08-23T14:00:00.000Z",
    })
    await store.putRawMessage({
      resolved,
      envelope,
      rawMime: rawIngestFallback,
      classification: { placement: "imbox", candidate: false, trustReason: "retry without candidate" },
    })
    expect(service.container.readJson<MailScreenerCandidate>(`candidates/candidate_${builtFallback.message.id}.json`)).toEqual(
      expect.objectContaining({ status: "pending", placement: "screener" }),
    )

    // 412 winner path with existing ingestTx and racing ingest tx removal.
    const rawRace412Tx = sampleRaw("412 winner with ingest tx")
    const builtRace412Tx = await buildEncryptedStoredMailMessage({ resolved, envelope, rawMime: rawRace412Tx })
    service.container.setJson(builtRace412Tx.message.rawObject, builtRace412Tx.rawPayload)
    service.container.setJson(`transactions/${builtRace412Tx.message.id}.ingest.json`, {
      schemaVersion: 1,
      txId: "tx_ingest_412_loser",
      kind: "ingest",
      agentId: "agent-alpha",
      messageId: builtRace412Tx.message.id,
      rawObject: builtRace412Tx.message.rawObject,
      rawSha256: builtRace412Tx.message.rawSha256,
      rawSize: builtRace412Tx.message.rawSize,
      initialPlacement: "screener",
      candidate: builtRace412Tx.candidate,
      updatedAt: "2026-08-23T15:00:00.000Z",
    })
    let injectWinnerAtUpload = true
    service.container.beforeUpload = (name) => {
      if (injectWinnerAtUpload && name === `messages/${builtRace412Tx.message.id}.json`) {
        injectWinnerAtUpload = false
        service.container.setJson(name, builtRace412Tx.message)
      }
    }
    service.container.afterUpload = (name) => {
      if (name.startsWith("message-index/agent-alpha/") && name.endsWith(`__${builtRace412Tx.message.id}.json`)) {
        // Simulate winner clearing its own ingest tx before the 412 loser calls deleteIngestTransactionIfMatching!
        service.container.blobs.delete(`transactions/${builtRace412Tx.message.id}.ingest.json`)
      }
    }
    const loserResult = await store.putRawMessage({
      resolved,
      envelope,
      rawMime: rawRace412Tx,
      classification: { placement: "imbox", candidate: false, trustReason: "loser without candidate" },
    })
    service.container.beforeUpload = undefined
    service.container.afterUpload = undefined
    expect(loserResult.created).toBe(false)
    // 412 winner path when winner already finished and cleared ingestTx (no ingestTx present).
    const rawRace412Clean = sampleRaw("412 winner without ingest tx")
    const builtRace412Clean = await buildEncryptedStoredMailMessage({ resolved, envelope, rawMime: rawRace412Clean })
    service.container.setJson(builtRace412Clean.message.rawObject, builtRace412Clean.rawPayload)
    let injectCleanWinner = true
    service.container.beforeUpload = (name) => {
      if (injectCleanWinner && name === `messages/${builtRace412Clean.message.id}.json`) {
        injectCleanWinner = false
        service.container.setJson(name, builtRace412Clean.message)
      }
    }
    const cleanLoser = await store.putRawMessage({ resolved, envelope, rawMime: rawRace412Clean })
    service.container.beforeUpload = undefined
    expect(cleanLoser.created).toBe(false)
    expect(cleanLoser.message.id).toBe(builtRace412Clean.message.id)
  })

  it("preserves current authoritative placement when placement changes race recovery at every interleaving point", async () => {
    const service = new TransactionalFakeBlobServiceClient()
    let beforeCacheHook: (() => Promise<void> | void) | undefined
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-tx-race-cache-"))
    tempRoots.push(dir)
    const cacheOptions: MailSearchCacheOptions = {
      cacheDirForAgent: (agentId: string) => {
        beforeCacheHook?.()
        return path.join(dir, agentId)
      },
    }
    const store = new AzureBlobMailroomStore({
      serviceClient: service as unknown as BlobServiceClient,
      containerName: "mailroom",
      mailSearchCache: cacheOptions,
    })
    const { registry, keys } = provisionMailboxRegistry({ agentId: "agent-alpha" })
    const resolved = resolveMailAddress(registry, "agent-alpha@ouro.bot")!
    const envelope = { mailFrom: "sender@example.test", rcptTo: ["agent-alpha@ouro.bot"] }

    const { message } = await store.putRawMessage({
      resolved,
      envelope,
      rawMime: sampleRaw("Racing placement proof"),
      receivedAt: new Date("2026-08-24T00:00:00.000Z"),
    })

    // Interleaving A: placement changes to "imbox" right before recovery's pre-index check.
    await store.updateMessagePlacement(message.id, "screener")
    let raceBeforeIndex = true
    let placementReads = 0
    service.container.beforeDownload = (name) => {
      if (raceBeforeIndex && name === `placements/${message.id}.json`) {
        placementReads += 1
        if (placementReads === 2) {
          raceBeforeIndex = false
          service.container.setJson(`placements/${message.id}.json`, {
            schemaVersion: 1,
            messageId: message.id,
            agentId: "agent-alpha",
            placement: "imbox",
            revision: 2,
            updatedAt: "2026-08-24T00:01:00.000Z",
            txId: "tx_race_before_index",
          })
        }
      }
    }
    const recoveredA = await store.recoverMessage(message.id, { privateKeys: keys })
    service.container.beforeDownload = undefined
    expect(recoveredA.placement).toBe("imbox")
    expect(recoveredA.placementRevision).toBe(2)
    expect((await store.getMessage(message.id))?.placement).toBe("imbox")
    expect(service.container.indexNamesFor("agent-alpha", message.id)).toEqual([
      expect.stringContaining("__native__imbox__~__"),
    ])
    expect(searchMailSearchCache({ agentId: "agent-alpha", placement: "imbox" }, cacheOptions)).toHaveLength(1)

    // Interleaving B: placement changes to "discarded" right after index write, before cache write.
    let raceBeforeCache = true
    service.container.afterUpload = (name) => {
      if (raceBeforeCache && name.startsWith("message-index/agent-alpha/") && name.includes("__imbox__")) {
        raceBeforeCache = false
        service.container.setJson(`placements/${message.id}.json`, {
          schemaVersion: 1,
          messageId: message.id,
          agentId: "agent-alpha",
          placement: "discarded",
          revision: 3,
          updatedAt: "2026-08-24T00:02:00.000Z",
          txId: "tx_race_before_cache",
        })
      }
    }
    const recoveredB = await store.recoverMessage(message.id, { privateKeys: keys })
    service.container.afterUpload = undefined
    expect(recoveredB.placement).toBe("discarded")
    expect(recoveredB.placementRevision).toBe(3)
    expect(service.container.indexNamesFor("agent-alpha", message.id)).toEqual([
      expect.stringContaining("__native__discarded__~__"),
    ])
    expect(searchMailSearchCache({ agentId: "agent-alpha", placement: "discarded" }, cacheOptions)).toHaveLength(1)

    // Interleaving C: placement changes to "quarantine" AFTER cache write, caught by post-write verification!
    let raceAfterCache = true
    beforeCacheHook = () => {
      if (raceAfterCache) {
        raceAfterCache = false
        service.container.setJson(`placements/${message.id}.json`, {
          schemaVersion: 1,
          messageId: message.id,
          agentId: "agent-alpha",
          placement: "quarantine",
          revision: 4,
          updatedAt: "2026-08-24T00:03:00.000Z",
          txId: "tx_race_after_cache",
        })
      }
    }
    const recoveredC = await store.recoverMessage(message.id, { privateKeys: keys })
    beforeCacheHook = undefined
    expect(recoveredC.placement).toBe("quarantine")
    expect(recoveredC.placementRevision).toBe(4)
    expect(service.container.indexNamesFor("agent-alpha", message.id)).toEqual([
      expect.stringContaining("__native__quarantine__~__"),
    ])
    expect(searchMailSearchCache({ agentId: "agent-alpha", placement: "quarantine" }, cacheOptions)).toHaveLength(1)

    // Interleaving D: stale decision-written transaction (baseRevision: 4) superseded by placement revision 5 ("imbox")!
    service.container.setJson(`transactions/${message.id}.mutation.json`, {
      schemaVersion: 1,
      txId: "tx_stale_decision",
      kind: "decision",
      stage: "decision-written",
      agentId: "agent-alpha",
      messageId: message.id,
      baseRevision: 4,
      targetPlacement: "discarded",
      targetCandidateStatus: "discarded",
      decision: {
        schemaVersion: 1,
        id: "decision_stale",
        agentId: "agent-alpha",
        messageId: message.id,
        candidateId: `candidate_${message.id}`,
        action: "discard",
        actor: familyActor,
        reason: "stale",
        previousPlacement: "quarantine",
        nextPlacement: "discarded",
        createdAt: "2026-08-24T00:04:00.000Z",
      },
      updatedAt: "2026-08-24T00:04:00.000Z",
    })
    service.container.setJson(`placements/${message.id}.json`, {
      schemaVersion: 1,
      messageId: message.id,
      agentId: "agent-alpha",
      placement: "imbox",
      revision: 5,
      updatedAt: "2026-08-24T00:05:00.000Z",
      txId: "tx_newer_winner",
    })
    const recoveredD = await store.recoverMessage(message.id)
    expect(recoveredD.placement).toBe("imbox")
    expect(recoveredD.placementRevision).toBe(5)
    expect(service.container.readJson(`transactions/${message.id}.mutation.json`)).toBeNull()
    expect(service.container.indexNamesFor("agent-alpha", message.id)).toEqual([
      expect.stringContaining("__native__imbox__~__"),
    ])

    // Interleaving E: stale placement-pending transaction superseded by newer revision (including when a newer tx owns mutation blob)!
    service.container.setJson(`transactions/${message.id}.mutation.json`, {
      schemaVersion: 1,
      txId: "tx_stale_placement",
      kind: "placement",
      stage: "placement-pending",
      agentId: "agent-alpha",
      messageId: message.id,
      baseRevision: 4,
      targetPlacement: "discarded",
      updatedAt: "2026-08-24T00:05:30.000Z",
    })
    let swapMutationOwner = true
    service.container.beforeGetProperties = (name) => {
      if (swapMutationOwner && name === `placements/${message.id}.json`) {
        swapMutationOwner = false
        // Replace mutation tx with a newer owner before the stale tx checks deleteMutationTransactionIfMatching.
        service.container.setJson(`transactions/${message.id}.mutation.json`, {
          schemaVersion: 1,
          txId: "tx_newer_owner_preserved",
          kind: "placement",
          stage: "placement-written",
          agentId: "agent-alpha",
          messageId: message.id,
          baseRevision: 4,
          targetPlacement: "imbox",
          targetRevision: 5,
          updatedAt: "2026-08-24T00:05:35.000Z",
        })
      }
    }
    const recoveredE = await store.recoverMessage(message.id)
    service.container.beforeGetProperties = undefined
    expect(recoveredE.placement).toBe("imbox")
    expect(recoveredE.placementRevision).toBe(5)
    expect(service.container.readJson(`transactions/${message.id}.mutation.json`)).toBeNull()

    // Interleaving F: concurrent updateMessagePlacement with ETag CAS 412 conflict converges to single winner!
    let forceOneCasConflict = true
    service.container.beforeUpload = (name, ctx) => {
      if (forceOneCasConflict && name === `placements/${message.id}.json` && ctx.options?.conditions?.ifMatch) {
        forceOneCasConflict = false
        // Bump underlying etag + revision concurrently before uploadData evaluates ifMatch.
        service.container.setJson(name, {
          schemaVersion: 1,
          messageId: message.id,
          agentId: "agent-alpha",
          placement: "discarded",
          revision: 6,
          updatedAt: "2026-08-24T00:06:00.000Z",
          txId: "tx_concurrent_cas_winner",
        })
      }
    }
    const casResult = await store.updateMessagePlacement(message.id, "quarantine")
    service.container.beforeUpload = undefined
    expect(casResult?.placement).toBe("discarded")
    expect(service.container.readJson<MailPlacementRecord>(`placements/${message.id}.json`)?.revision).toBe(6)
    expect(service.container.indexNamesFor("agent-alpha", message.id)).toEqual([
      expect.stringContaining("__native__discarded__~__"),
    ])

    // Interleaving G: persistent mutation tx replacement during decision-pending advances safely without clobbering newer tx.
    service.container.setJson(`transactions/${message.id}.mutation.json`, {
      schemaVersion: 1,
      txId: "tx_pending_replaced",
      kind: "decision",
      stage: "decision-pending",
      agentId: "agent-alpha",
      messageId: message.id,
      baseRevision: 6,
      targetPlacement: "imbox",
      targetCandidateStatus: "allowed",
      decision: {
        schemaVersion: 1,
        id: "decision_pending_replaced",
        agentId: "agent-alpha",
        messageId: message.id,
        action: "allow-sender",
        actor: familyActor,
        reason: "replaced mid-flight",
        previousPlacement: "discarded",
        nextPlacement: "imbox",
        createdAt: "2026-08-24T00:07:00.000Z",
      },
      updatedAt: "2026-08-24T00:07:00.000Z",
    })
    let replaceAfterDecision = true
    service.container.afterUpload = (name) => {
      if (replaceAfterDecision && name === "decisions/agent-alpha.json") {
        replaceAfterDecision = false
        service.container.setJson(`transactions/${message.id}.mutation.json`, {
          schemaVersion: 1,
          txId: "tx_newer_placement_owner",
          kind: "placement",
          stage: "placement-pending",
          agentId: "agent-alpha",
          messageId: message.id,
          baseRevision: 6,
          targetPlacement: "quarantine",
          updatedAt: "2026-08-24T00:07:05.000Z",
        })
      }
    }
    const afterReplace = await store.recoverMessage(message.id)
    service.container.afterUpload = undefined
    expect(afterReplace.placement).toBe("quarantine")
    expect(afterReplace.placementRevision).toBe(7)

    // Interleaving H: updateMessagePlacement records any stranded decision-pending record before writing new placement.
    service.container.setJson(`transactions/${message.id}.mutation.json`, {
      schemaVersion: 1,
      txId: "tx_stranded_decision",
      kind: "decision",
      stage: "decision-pending",
      agentId: "agent-alpha",
      messageId: message.id,
      baseRevision: 7,
      targetPlacement: "discarded",
      targetCandidateStatus: "discarded",
      decision: {
        schemaVersion: 1,
        id: "decision_stranded_preserved",
        agentId: "agent-alpha",
        messageId: message.id,
        action: "discard",
        actor: familyActor,
        reason: "stranded pending decision",
        previousPlacement: "quarantine",
        nextPlacement: "discarded",
        createdAt: "2026-08-24T00:08:00.000Z",
      },
      updatedAt: "2026-08-24T00:08:00.000Z",
    })
    const movedAfterStranded = await store.updateMessagePlacement(message.id, "imbox")
    expect(movedAfterStranded?.placement).toBe("imbox")
    expect((await store.listMailDecisions("agent-alpha")).some((entry) => entry.id === "decision_stranded_preserved")).toBe(true)

    // Interleaving I: endless placement churn fails explicitly after bounded convergence passes.
    let churnRev = 9
    beforeCacheHook = () => {
      churnRev += 1
      service.container.setJson(`placements/${message.id}.json`, {
        schemaVersion: 1,
        messageId: message.id,
        agentId: "agent-alpha",
        placement: churnRev % 2 === 0 ? "imbox" : "discarded",
        revision: churnRev,
        updatedAt: "2026-08-24T00:09:00.000Z",
        txId: `tx_churn_${churnRev}`,
      })
    }
    await expect(store.recoverMessage(message.id, { privateKeys: keys })).rejects.toThrow(/did not stabilize after 4 convergence passes/)
    beforeCacheHook = undefined

    // Interleaving J: exhausted CAS retries fail explicitly, and non-412 placement/getProperties errors propagate.
    service.container.beforeUpload = (name) => {
      if (name === `placements/${message.id}.json`) {
        throw Object.assign(new Error("always 412"), { statusCode: 412 })
      }
    }
    await expect(store.updateMessagePlacement(message.id, "imbox")).rejects.toThrow(/conflicted after 5 attempts/)

    service.container.beforeUpload = (name) => {
      if (name === `placements/${message.id}.json`) {
        throw Object.assign(new Error("storage 503"), { statusCode: 503 })
      }
    }
    await expect(store.updateMessagePlacement(message.id, "imbox")).rejects.toThrow("storage 503")
    service.container.beforeUpload = undefined

    service.container.beforeGetProperties = (name) => {
      if (name === `placements/${message.id}.json`) {
        throw new Error("properties permission denied")
      }
    }
    await expect(store.updateMessagePlacement(message.id, "imbox")).rejects.toThrow(/properties permission denied/)
    service.container.beforeGetProperties = undefined
  })

  it("never overwrites committed body/key and rejects mismatched or corrupt raw payloads without publishing", async () => {
    const service = new TransactionalFakeBlobServiceClient()
    const { options: cacheOptions } = makeCacheOptions()
    const store = new AzureBlobMailroomStore({
      serviceClient: service as unknown as BlobServiceClient,
      containerName: "mailroom",
      mailSearchCache: cacheOptions,
    })
    const { registry, keys } = provisionMailboxRegistry({ agentId: "agent-alpha" })
    const resolved = resolveMailAddress(registry, "agent-alpha@ouro.bot")!
    const envelope = { mailFrom: "sender@example.test", rcptTo: ["agent-alpha@ouro.bot"] }

    // 1. Same-key raw blob already exists (e.g. crash before message commit or concurrent identical-key upload):
    // conditional create 412 preserves the existing encrypted raw ciphertext bytes untouched!
    const rawSameKey = sampleRaw("Immutable raw proof")
    const built = await buildEncryptedStoredMailMessage({ resolved, envelope, rawMime: rawSameKey })
    service.container.setJson(built.message.rawObject, built.rawPayload)
    const originalRawBytes = service.container.blobs.get(built.message.rawObject)!.data!.toString("utf-8")

    const committed = await store.putRawMessage({ resolved, envelope, rawMime: rawSameKey })
    expect(committed.created).toBe(true)
    expect(service.container.blobs.get(built.message.rawObject)!.data!.toString("utf-8")).toBe(originalRawBytes)
    expect((await store.readRawMime(committed.message, keys))?.toString("utf-8")).toContain("Immutable raw proof")

    // 2. Same-key raw blob already exists but is invalid or belongs to another key -> fails closed, never overwrites!
    const rawBadKey = sampleRaw("Bad existing raw key")
    const builtBadKey = await buildEncryptedStoredMailMessage({ resolved, envelope, rawMime: rawBadKey })
    service.container.setJson(builtBadKey.message.rawObject, { ...builtBadKey.rawPayload, keyId: "wrong_key" })
    await expect(store.putRawMessage({ resolved, envelope, rawMime: rawBadKey })).rejects.toThrow(/raw object .* invalid or does not match key/)
    expect(service.container.readJson<EncryptedPayload>(builtBadKey.message.rawObject)?.keyId).toBe("wrong_key")

    // Non-412 raw upload error propagates.
    const rawUpload503 = sampleRaw("Raw upload 503")
    service.container.beforeUpload = (name) => {
      if (name.startsWith("raw/")) throw Object.assign(new Error("raw 503"), { statusCode: 503 })
    }
    await expect(store.putRawMessage({ resolved, envelope, rawMime: rawUpload503 })).rejects.toThrow("raw 503")
    service.container.beforeUpload = undefined

    // 3. Mismatched rawSha256 / rawSize on existing committed message AND 412 winner fails closed and publishes nothing!
    const rawMismatch = sampleRaw("Digest mismatch proof")
    const builtMismatch = await buildEncryptedStoredMailMessage({ resolved, envelope, rawMime: rawMismatch })
    service.container.setJson(builtMismatch.message.rawObject, builtMismatch.rawPayload)
    service.container.setJson(`messages/${builtMismatch.message.id}.json`, {
      ...builtMismatch.message,
      rawSha256: "f".repeat(64),
    })
    await expect(store.putRawMessage({ resolved, envelope, rawMime: rawMismatch })).rejects.toThrow(/raw payload mismatch/)
    expect(service.container.indexNamesFor("agent-alpha", builtMismatch.message.id)).toEqual([])
    expect(searchMailSearchCache({ agentId: "agent-alpha" }, cacheOptions).some((doc) => doc.messageId === builtMismatch.message.id)).toBe(false)

    // 412 winner path with mismatched rawSize also fails closed before loser raw cleanup or downstream writes!
    const rawMismatch412 = sampleRaw("412 size mismatch proof")
    const otherProvision = provisionMailboxRegistry({ agentId: "agent-alpha" })
    const otherResolved = resolveMailAddress(otherProvision.registry, "agent-alpha@ouro.bot")!
    const builtMismatch412 = await buildEncryptedStoredMailMessage({ resolved: otherResolved, envelope, rawMime: rawMismatch412 })
    service.container.setJson(builtMismatch412.message.rawObject, builtMismatch412.rawPayload)
    let injectBadWinner412 = true
    service.container.beforeUpload = (name) => {
      if (injectBadWinner412 && name === `messages/${builtMismatch412.message.id}.json`) {
        injectBadWinner412 = false
        service.container.setJson(name, { ...builtMismatch412.message, rawSize: builtMismatch412.message.rawSize + 99 })
      }
    }
    await expect(store.putRawMessage({ resolved, envelope, rawMime: rawMismatch412 })).rejects.toThrow(/raw payload mismatch/)
    service.container.beforeUpload = undefined
    expect(service.container.indexNamesFor("agent-alpha", builtMismatch412.message.id)).toEqual([])
    expect(searchMailSearchCache({ agentId: "agent-alpha" }, cacheOptions).some((doc) => doc.messageId === builtMismatch412.message.id)).toBe(false)

    // 4. Missing or key-mismatched committed raw blob fails closed on retry AND 412 winner!
    const rawMissingBlob = sampleRaw("Missing committed raw blob")
    const builtMissing = await buildEncryptedStoredMailMessage({ resolved, envelope, rawMime: rawMissingBlob })
    service.container.setJson(`messages/${builtMissing.message.id}.json`, builtMissing.message)
    await expect(store.putRawMessage({ resolved, envelope, rawMime: rawMissingBlob })).rejects.toThrow(/raw object .* is missing or invalid/)
    expect(service.container.indexNamesFor("agent-alpha", builtMissing.message.id)).toEqual([])

    service.container.setJson(builtMissing.message.rawObject, { ...builtMissing.rawPayload, keyId: "other_key_id" })
    await expect(store.putRawMessage({ resolved, envelope, rawMime: rawMissingBlob })).rejects.toThrow(/raw object key other_key_id does not match committed key/)
    expect(service.container.indexNamesFor("agent-alpha", builtMissing.message.id)).toEqual([])

    // 5. recoverMessage with privateKeys detects tampered raw ciphertext whose decrypted bytes mismatch rawSha256!
    const rawTampered = sampleRaw("Tampered raw plaintext")
    const { message: tamperedMsg } = await store.putRawMessage({ resolved, envelope, rawMime: rawTampered })
    // Remove cache + index so we can prove recoverMessage publishes neither on tamper!
    for (const indexName of service.container.indexNamesFor("agent-alpha", tamperedMsg.id)) {
      service.container.blobs.delete(indexName)
    }
    const tamperedCachePath = path.join(cacheOptions.cacheDirForAgent!("agent-alpha"), `${tamperedMsg.id}.json`)
    fs.unlinkSync(tamperedCachePath)
    resetMailSearchCacheForTests()
    const forgedRaw = encryptForMailKey(Buffer.from("FORGED DIFFERENT PAYLOAD"), resolved.publicKeyPem, resolved.keyId)
    service.container.setJson(tamperedMsg.rawObject, forgedRaw)

    await expect(store.recoverMessage(tamperedMsg.id, { privateKeys: keys })).rejects.toThrow(/raw payload mismatch/)
    expect(service.container.indexNamesFor("agent-alpha", tamperedMsg.id)).toEqual([])
    expect(fs.existsSync(tamperedCachePath)).toBe(false)

    // 6. recoverMessage rejects ingest transaction whose rawObject disagrees with committed message!
    const rawTxMismatch = sampleRaw("Tx rawObject mismatch")
    const { message: txMismatchMsg } = await store.putRawMessage({ resolved, envelope, rawMime: rawTxMismatch })
    service.container.setJson(`transactions/${txMismatchMsg.id}.ingest.json`, {
      schemaVersion: 1,
      txId: "tx_bad_raw_ref",
      kind: "ingest",
      agentId: "agent-alpha",
      messageId: txMismatchMsg.id,
      rawObject: `raw/${txMismatchMsg.id}.${"0".repeat(64)}.json`,
      rawSha256: txMismatchMsg.rawSha256,
      rawSize: txMismatchMsg.rawSize,
      initialPlacement: "screener",
      updatedAt: "2026-08-25T00:00:00.000Z",
    })
    await expect(store.recoverMessage(txMismatchMsg.id, { privateKeys: keys })).rejects.toThrow(/does not match transaction raw object/)

    // 7. recoverMessage on absent message returns recovered: false cleanly; non-Error throw emits recovery_error.
    expect(await store.recoverMessage("mail_absent")).toEqual({ messageId: "mail_absent", recovered: false, message: null })
    const origGetBlob = service.container.getBlockBlobClient.bind(service.container)
    service.container.getBlockBlobClient = ((name: string) => {
      if (name === `messages/${committed.message.id}.json`) {
        return {
          name,
          exists: async () => { throw "non-error recovery failure" },
        } as unknown as TransactionalFakeBlockBlobClient
      }
      return origGetBlob(name)
    }) as typeof service.container.getBlockBlobClient
    await expect(store.recoverMessage(committed.message.id)).rejects.toBe("non-error recovery failure")
    service.container.getBlockBlobClient = origGetBlob

    // 8. Repeated recovery after full convergence is a clean idempotent no-op.
    const firstRecover = await store.recoverMessage(committed.message.id, { privateKeys: keys })
    const msgUploadsBefore = service.container.blobs.get(`messages/${committed.message.id}.json`)!.uploads
    const rawUploadsBefore = service.container.blobs.get(committed.message.rawObject)!.uploads
    const secondRecover = await store.recoverMessage(committed.message.id, { privateKeys: keys })
    expect(secondRecover).toEqual(firstRecover)
    expect(service.container.blobs.get(`messages/${committed.message.id}.json`)!.uploads).toBe(msgUploadsBefore)
    expect(service.container.blobs.get(committed.message.rawObject)!.uploads).toBe(rawUploadsBefore)
    expect(decryptMessages([secondRecover.message!], keys)[0]?.private.subject).toBe("Immutable raw proof")
  })

  it("protects in-flight transaction raw objects during orphan sweep and supports custom candidate ids", async () => {
    const service = new TransactionalFakeBlobServiceClient()
    const store = new AzureBlobMailroomStore({
      serviceClient: service as unknown as BlobServiceClient,
      containerName: "mailroom",
    })
    const { registry } = provisionMailboxRegistry({ agentId: "agent-alpha" })
    const resolved = resolveMailAddress(registry, "agent-alpha@ouro.bot")!
    const old = new Date("2026-01-01T00:00:00.000Z")
    const fp = "a".repeat(64)

    // Seed an in-flight ingest transaction referencing an old raw object, plus a mutation tx without rawObject, plus a true orphan.
    const protectedRaw = `raw/mail_inflight.${fp}.json`
    const lateProtectedRaw = `raw/mail_late_tx.${fp}.json`
    const orphanRaw = `raw/mail_true_orphan.${fp}.json`
    service.container.setJson(protectedRaw, { placeholder: true }, old)
    service.container.setJson(lateProtectedRaw, { placeholder: true }, old)
    service.container.setJson(orphanRaw, { placeholder: true }, old)
    service.container.setJson("transactions/mail_inflight.ingest.json", {
      schemaVersion: 1,
      txId: "tx_inflight",
      kind: "ingest",
      agentId: "agent-alpha",
      messageId: "mail_inflight",
      rawObject: protectedRaw,
      rawSha256: fp,
      rawSize: 10,
      initialPlacement: "screener",
      updatedAt: old.toISOString(),
    }, old)
    service.container.setJson("transactions/mail_other.mutation.json", {
      schemaVersion: 1,
      txId: "tx_mut",
      kind: "placement",
    }, old)

    // Inject late ingest transaction right after the raw/ listing completes, before delete-time re-check.
    const realList = service.container.listBlobsFlat.bind(service.container)
    let rawListed = false
    service.container.listBlobsFlat = async function* (options = {}) {
      yield* realList(options)
      if (options.prefix === "raw/" && !rawListed) {
        rawListed = true
        service.container.setJson("transactions/mail_late_tx.ingest.json", { rawObject: lateProtectedRaw }, old)
      }
    }
    const sweep = await store.sweepOrphanedEncryptedRaw({ minAgeMs: 0, now: new Date("2026-08-25T00:00:00.000Z") })
    service.container.listBlobsFlat = realList
    expect(sweep.deleted).toBe(1)
    expect(service.container.blobs.has(protectedRaw)).toBe(true)
    expect(service.container.blobs.has(lateProtectedRaw)).toBe(true)
    expect(service.container.blobs.has(orphanRaw)).toBe(false)

    // Decision against message with non-standard custom candidate id resolves it cleanly via fallback scan.
    const { message } = await store.putRawMessage({
      resolved,
      envelope: { mailFrom: "custom@example.test", rcptTo: ["agent-alpha@ouro.bot"] },
      rawMime: sampleRaw("Custom candidate id"),
      classification: { placement: "imbox", candidate: false, trustReason: "known" },
    })
    await store.putScreenerCandidate({
      schemaVersion: 1,
      id: "cand_custom_id",
      agentId: "agent-alpha",
      mailboxId: "mailbox_agent-alpha",
      messageId: message.id,
      senderEmail: "custom@example.test",
      senderDisplay: "custom@example.test",
      recipient: "agent-alpha@ouro.bot",
      placement: "imbox",
      status: "pending",
      trustReason: "custom",
      firstSeenAt: "2026-08-25T00:00:00.000Z",
      lastSeenAt: "2026-08-25T00:00:00.000Z",
      messageCount: 1,
    })
    const decided = await applyMailDecision({
      store,
      agentId: "agent-alpha",
      messageId: message.id,
      action: "discard",
      actor: familyActor,
      reason: "custom candidate decision",
    })
    expect(decided.candidateId).toBe("cand_custom_id")
    expect(service.container.readJson<MailScreenerCandidate>("candidates/cand_custom_id.json")).toEqual(
      expect.objectContaining({ status: "discarded", resolvedByDecisionId: decided.id }),
    )

    // Decision on a message with NO candidate succeeds cleanly too.
    const { message: noCandMsg } = await store.putRawMessage({
      resolved,
      envelope: { mailFrom: "direct@example.test", rcptTo: ["agent-alpha@ouro.bot"] },
      rawMime: sampleRaw("Direct no candidate"),
      classification: { placement: "imbox", candidate: false, trustReason: "known" },
    })
    const directDecision = await applyMailDecision({
      store,
      agentId: "agent-alpha",
      messageId: noCandMsg.id,
      action: "quarantine",
      actor: familyActor,
      reason: "direct quarantine",
    })
    expect(directDecision.candidateId).toBeUndefined()
    expect((await store.getMessage(noCandMsg.id))?.placement).toBe("quarantine")
  })

  it("validates recovery protocol records and preserves candidate/decision idempotency in FileMailroomStore", async () => {
    // Pure validators and parsers in ingest-recovery.ts.
    expect(isValidMailPlacement("imbox")).toBe(true)
    expect(isValidMailPlacement("unknown")).toBe(false)
    expect(isEncryptedPayload(null)).toBe(false)
    expect(isEncryptedPayload([])).toBe(false)

    const { registry } = provisionMailboxRegistry({ agentId: "agent-alpha" })
    const resolved = resolveMailAddress(registry, "agent-alpha@ouro.bot")!
    const built = await buildEncryptedStoredMailMessage({
      resolved,
      envelope: { mailFrom: "sender@example.test", rcptTo: ["agent-alpha@ouro.bot"] },
      rawMime: sampleRaw("Validator check"),
    })
    expect(() => validateStoredEncryptedMessage({ ...built.message, compartmentKind: "delegated" }, built.message.id, "committed message"))
      .toThrow(/compartment, placement, or timestamp metadata is invalid/)
    expect(() => validateStoredEncryptedMessage({ ...built.message, placement: "bogus" }, built.message.id, "committed message"))
      .toThrow(/compartment, placement, or timestamp metadata is invalid/)
    expect(() => validateStoredEncryptedMessage({ ...built.message, receivedAt: "" }, built.message.id, "committed message"))
      .toThrow(/compartment, placement, or timestamp metadata is invalid/)

    expect(parseMailPlacementRecord(null, "mail_1")).toBeNull()
    expect(parseMailPlacementRecord({ schemaVersion: 1, messageId: "mail_1", agentId: "agent-alpha", placement: "imbox", revision: 0, updatedAt: "2026-08-25T00:00:00.000Z" }, "mail_1")).toBeNull()
    expect(parseMailPlacementRecord({
      schemaVersion: 1,
      messageId: "mail_1",
      agentId: "agent-alpha",
      placement: "imbox",
      revision: 1,
      updatedAt: "2026-08-25T00:00:00.000Z",
    }, "mail_1")).toEqual({
      schemaVersion: 1,
      messageId: "mail_1",
      agentId: "agent-alpha",
      placement: "imbox",
      revision: 1,
      updatedAt: "2026-08-25T00:00:00.000Z",
    })

    expect(parseMailIngestTransaction(null, "mail_1")).toBeNull()
    expect(parseMailIngestTransaction({ schemaVersion: 1, kind: "ingest", messageId: "mail_wrong" }, "mail_1")).toBeNull()
    expect(parseMailMutationTransaction(null, "mail_1")).toBeNull()
    expect(parseMailMutationTransaction({ schemaVersion: 1, kind: "decision", stage: "bad-stage", txId: "t", agentId: "a", messageId: "mail_1", baseRevision: 0, targetPlacement: "imbox", updatedAt: "now" }, "mail_1")).toBeNull()
    expect(parseMailMutationTransaction({ schemaVersion: 1, kind: "decision", stage: "decision-written", txId: "t", agentId: "a", messageId: "mail_1", baseRevision: 0, targetPlacement: "imbox", updatedAt: "now" }, "mail_1")).toBeNull()

    expect(decisionIntentMatches({
      schemaVersion: 1,
      id: "decision_1",
      agentId: "agent-alpha",
      messageId: "mail_1",
      action: "discard",
      actor: { kind: "agent", agentId: "agent-alpha" },
      reason: "spam",
      previousPlacement: "screener",
      nextPlacement: "discarded",
      createdAt: "2026-08-25T00:00:00.000Z",
    }, {
      agentId: "agent-alpha",
      messageId: "mail_1",
      action: "discard",
      actor: { kind: "agent", agentId: "agent-alpha" },
      reason: "spam",
      decisionId: "decision_1",
    })).toBe(true)

    expect(decisionIntentMatches({
      schemaVersion: 1,
      id: "decision_2",
      agentId: "agent-alpha",
      messageId: "mail_1",
      action: "discard",
      actor: { kind: "agent", agentId: "agent-alpha" },
      reason: "spam",
      previousPlacement: "screener",
      nextPlacement: "discarded",
      createdAt: "2026-08-25T00:00:00.000Z",
    }, {
      agentId: "agent-alpha",
      messageId: "mail_1",
      action: "discard",
      actor: { kind: "agent", agentId: "agent-alpha" },
      reason: "spam",
    })).toBe(true)

    // FileMailroomStore: never overwrites existing candidate and deduplicates decisions by id.
    const rootDir = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-tx-file-store-"))
    tempRoots.push(rootDir)
    const fileStore = new FileMailroomStore({ rootDir })
    const rawFile = sampleRaw("File store safety")
    const first = await fileStore.putRawMessage({
      resolved,
      envelope: { mailFrom: "sender@example.test", rcptTo: ["agent-alpha@ouro.bot"] },
      rawMime: rawFile,
    })
    const existingCandidate = (await fileStore.listScreenerCandidates({ agentId: "agent-alpha" }))[0]!
    await fileStore.updateScreenerCandidate({ ...existingCandidate, status: "allowed", placement: "imbox", resolvedByDecisionId: "decision_file_1" })
    // Simulate crash where message file was absent while resolved candidate existed.
    fs.unlinkSync(path.join(rootDir, "messages", `${first.message.id}.json`))
    await fileStore.putRawMessage({
      resolved,
      envelope: { mailFrom: "sender@example.test", rcptTo: ["agent-alpha@ouro.bot"] },
      rawMime: rawFile,
    })
    expect((await fileStore.listScreenerCandidates({ agentId: "agent-alpha" }))[0]?.status).toBe("allowed")

    const d1 = await applyMailDecision({
      store: fileStore,
      agentId: "agent-alpha",
      messageId: first.message.id,
      action: "discard",
      actor: familyActor,
      reason: "idempotent file decision",
      decisionId: "decision_file_idem",
    })
    const d2 = await fileStore.recordMailDecision({
      id: "decision_file_idem",
      agentId: "agent-alpha",
      messageId: first.message.id,
      action: "discard",
      actor: familyActor,
      reason: "idempotent file decision",
      previousPlacement: "screener",
      nextPlacement: "discarded",
    })
    expect(d2).toEqual(d1)
    expect(await fileStore.listMailDecisions("agent-alpha")).toHaveLength(1)
  })
})
