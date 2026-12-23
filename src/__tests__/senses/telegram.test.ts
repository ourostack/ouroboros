import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { createHash, createHmac } from "node:crypto"
import { describe, expect, it, vi } from "vitest"

import { createLogger } from "../../nerves"
import { emitNervesEvent, setRuntimeLogger } from "../../nerves/runtime"
import { createTelegramSenseApp, opaqueTelegramSubject, telegramAcceptanceAuditOwnerDigest } from "../../senses/telegram"
import { telegramApprovalEvidenceMac, telegramEvidenceDigest } from "../../senses/telegram-evidence"
import { butlerTelegramAcceptance, butlerTelegramReceiptMac, recordButlerTelegramTurn } from "../../products/butler-telegram-receipts"
import { butlerOwnerSession } from "../../products/butler-telegram"
import { TELEGRAM_ACCEPTANCE_AUDIT_HEAD_RELATIVE_PATH, TELEGRAM_ACCEPTANCE_AUDIT_RELATIVE_PATH, verifyTelegramAuditLedger } from "../../senses/telegram-audit-ledger"
import { splitTelegramText, type TelegramBotApi, type TelegramInboundMessage, type TelegramLongPoll } from "../../senses/telegram-client"
import { splitTelegramMarkdown } from "../../senses/telegram-markdown"
import { getSenseSessionPath } from "../../senses/shared-turn"
import { FIXED_USENET_SYSTEM_FAILSAFE } from "../../senses/sanctuary-sab"
import { FileTelegramEffectJournal, prepareTelegramEffect } from "../../senses/telegram-effect-adapter"
import { createObligation, markObligationReturnReady, readObligation } from "../../arc/obligations"
import { resolveToolDefinition } from "../../repertoire/tools"
import { useButlerProduct } from "../test-helpers/butler-product"

const RECEIPT_DOMAIN = "ouroboros.telegram.turn-receipt.v3"
const RECEIPT_KEY = "k".repeat(43)
const HEX_DIGEST = "a".repeat(64)

function inboundReference(updateId: number, messageId: string): string {
  return `telegram-inbound:${createHmac("sha256", "k".repeat(43)).update(`${updateId}\0${messageId}`).digest("hex")}`
}

function receiptDigest(purpose: string, value: string): string {
  return createHmac("sha256", RECEIPT_KEY).update(`${RECEIPT_DOMAIN}\0${purpose}\0${value}`).digest("hex")
}

/** Every handled turn shows "typing…"; that is presence, not delivery, so these tests count only what the turn sent. */
function sent(request: unknown): unknown[][] {
  return (request as ReturnType<typeof vi.fn>).mock.calls.filter(([method]) => method !== "sendChatAction")
}

/** A Telegram API whose sends answer in order (an Error rejects); typing always succeeds. */
function deliveryApi(...answers: unknown[]): TelegramBotApi {
  return {
    request: vi.fn(async (method: string) => {
      if (method === "sendChatAction") return true
      const answer = answers.shift()
      if (answer instanceof Error) throw answer
      return answer
    }) as TelegramBotApi["request"],
    stop: vi.fn(),
  }
}

function validTurnReceipt(overrides: Record<string, unknown> = {}): Record<string, unknown> {
  return {
    schemaVersion: "sanctuary-telegram-turn-receipt-v3",
    scenarioHandleDigest: HEX_DIGEST,
    status: "success",
    errorCategory: null,
    updateDigest: "1".repeat(64),
    sequenceDigest: "2".repeat(64),
    responseDigest: "3".repeat(64),
    toolResultDigests: [],
    providerInvocationCount: 1,
    toolInvocationCount: 0,
    deliveryCount: 0,
    deliveries: [],
    completedAt: "2026-08-20T00:00:00.000Z",
    ...overrides,
  }
}

function receiptPath(root: string): string {
  return path.join(root, "state", "acceptance", "telegram-turns.ndjson")
}

function writeLedger(root: string, rows: string[]): void {
  fs.mkdirSync(path.dirname(receiptPath(root)), { recursive: true })
  fs.writeFileSync(receiptPath(root), `${rows.join("\n")}\n`, "utf8")
}

function readLedger(root: string): Record<string, unknown>[] {
  return fs.readFileSync(receiptPath(root), "utf8").trim().split("\n").map((line) => JSON.parse(line) as Record<string, unknown>)
}

function fixture(input: {
  agentName?: string
  approvalRuntime?: any
  pollRun?: () => Promise<void>
  botToken?: string
  acceptanceMarker?: () => { scenarioHandleDigest: string; label?: string } | null
  acceptanceReceiptRoot?: string
  runTurn?: any
  api?: TelegramBotApi
  runWithToolReceiptCollection?: any
  afterAcceptanceLedgerPreReadStat?: (filePath: string) => void
  authorizeEffect?: any
  ownerRoute?: any
  agentRoot?: string
  authorizeRelationshipEffect?: any
  privilegedFailsafe?: any
  admission?: any
  resolveRelationshipAuthorization?: any
} = {}) {
  const agentRoot = input.agentRoot ?? fs.mkdtempSync(path.join(os.tmpdir(), "telegram-sense-fixture-"))
  let onMessage: ((message: TelegramInboundMessage) => Promise<void>) | undefined
  let onUpdate: ((update: any) => Promise<boolean>) | undefined
  const poll: TelegramLongPoll = {
    pollOnce: vi.fn(async () => 0),
    run: vi.fn(input.pollRun ?? (async () => undefined)),
    stop: vi.fn(),
  }
  const api: TelegramBotApi = input.api ?? {
    request: vi.fn(async () => ({ message_id: 71 })),
    stop: vi.fn(),
  }
  const createLongPoll = vi.fn((options: any) => {
    onMessage = options.onMessage
    onUpdate = options.onUpdate
    return poll
  })
  const runTurn = input.runTurn ?? vi.fn(async (options: any) => {
    await options.deliverySink.onDelivery({ kind: "settle", text: "All systems nominal." })
    return {
      response: "All systems nominal.",
      ponderDeferred: false,
      deliveries: [{ kind: "settle", text: "All systems nominal." }],
      deliveryFailures: [],
    }
  })
  const approvalTransport = {
    sendApproval: vi.fn(),
    handleUpdate: vi.fn(async () => ({ handled: true, accepted: true, reason: "accepted" })),
    reconcileExpired: vi.fn(async () => undefined),
    terminalizeRecovered: vi.fn(async () => undefined),
  }
  const app = createTelegramSenseApp({
    agentName: input.agentName ?? "slugger",
    // As in production, only the Butler gets the Butler's owner session.
    ownerSession: input.agentName === "sanctuary" ? butlerOwnerSession : null,
    credentials: { botToken: input.botToken ?? "test-token", authorizedUserId: "42", authorizedChatId: "42" },
    identityKey: "k".repeat(43),
    migrateIdentity: async () => undefined,
    ...(input.ownerRoute ? { ownerRoute: input.ownerRoute } : {}),
    api,
    offsetStore: { load: () => 0, save: vi.fn() },
    createLongPoll,
    runTurn,
    approvalTransport: input.approvalRuntime ? undefined : approvalTransport,
    approvalRuntime: input.approvalRuntime,
    acceptanceMarker: input.acceptanceMarker,
    acceptanceReceiptRoot: input.acceptanceReceiptRoot,
    _agentRoot: agentRoot,
    _runWithToolReceiptCollection: input.runWithToolReceiptCollection,
    // The Butler's own turns take the evidence from his loaded product, as in production.
    ...(input.agentName === "sanctuary" ? {} : { acceptanceEvidence: { ...butlerTelegramAcceptance, recordTurn: (turn) => recordButlerTelegramTurn(turn, input.afterAcceptanceLedgerPreReadStat) } }),
    authorizeEffect: input.authorizeEffect,
    authorizeRelationshipEffect: input.authorizeRelationshipEffect,
    privilegedFailsafe: input.privilegedFailsafe,
    admission: input.admission,
    resolveRelationshipAuthorization: input.resolveRelationshipAuthorization,
  })
  return { app, api, poll, runTurn, approvalTransport, agentRoot, getOnMessage: () => onMessage!, getOnUpdate: () => onUpdate! }
}

function writeEligibleFailsafeRecord(eventRoot: string): string {
  const recordPath = path.join(eventRoot, "sanctuary", "sanctuary-usenet", "spend-guard.json")
  fs.mkdirSync(path.dirname(recordPath), { recursive: true })
  fs.writeFileSync(recordPath, `${JSON.stringify({
    schemaVersion: 2, agent: "sanctuary", source: "sanctuary-usenet", eventType: "usenet.protective_action", eventId: "spend-guard",
    summary: "Downloads paused", evidence: ["verified"], payloadPath: null, priority: "critical", receivedAt: "2026-08-29T19:55:00.000Z", recordPath,
    duplicateCount: 0, updatedAt: "2026-08-29T19:56:00.000Z", version: 1, observationRevision: "a".repeat(64), observationDigest: "b".repeat(64),
    transition: "opened", executionState: "retry_wait", generation: 1, attemptCount: 1, claimOwner: null, claimExpiresAt: null,
    nextAttemptAt: "2026-08-29T19:56:01.000Z", lastError: "provider unavailable", disposition: null, pendingObservation: null,
    dispatchEnabled: true, shouldWake: false, privilegedIngressNonce: "c".repeat(64), privilegedProtectiveAction: {
      action: "sabnzbd.pause", actionReceipt: "sabnzbd:pause:2026-08-29", transitionId: "spend-pause:2026-08-29:verified", critical: true,
      createdAt: "2026-08-29T19:55:00.000Z", expiresAt: "2099-01-01T00:00:00.000Z", verification: { verified: true, digest: "d".repeat(64), observedAt: "2026-08-29T19:55:01.000Z" },
    },
  }, null, 2)}\n`)
  return recordPath
}

describe("Telegram sense", () => {
  useButlerProduct()
  it("activates the required-read obligation for the exact authorized storage-and-shrink owner story", async () => {
    const preparedOptions: any[] = []
    const advertisedToolNames = ["unraid_get_storage", "sanctuary_get_media_optimization", "settle"]
    const f = fixture({
      agentName: "sanctuary",
      resolveRelationshipAuthorization: vi.fn(async (coordinates: any) => ({
        subject: { friendId: coordinates.friendId, admissionState: "active" },
        profileId: "sanctuary-owner",
        authorizedContextScopes: ["household.status"],
        advertisedToolNames,
        actor: { friendId: coordinates.friendId },
        authorizeTool: vi.fn(async () => ({ allowed: true })),
      })),
      runTurn: vi.fn(async (options: any) => {
        preparedOptions.push(await options.prepareRunAgentOptions({
          messages: [],
          currentUserMessages: [{ role: "user", content: options.userMessage }],
          resolvedContext: {},
          runAgentOptions: { toolContext: { signin: async () => undefined } },
        }))
        return { response: "", ponderDeferred: false, deliveries: [], deliveryFailures: [] }
      }),
    })

    await f.getOnMessage()({ updateId: 980, messageId: "981", userId: "42", chatId: "42", text: "What's using all the space, and can we make it smaller?" })
    await f.getOnMessage()({ updateId: 982, messageId: "983", userId: "42", chatId: "42", text: "How much space is left?" })

    expect(preparedOptions[0]).toMatchObject({
      requiredToolCalls: { names: ["unraid_get_storage", "sanctuary_get_media_optimization"] },
      toolContext: { relationshipAuthorization: { advertisedToolNames } },
    })
    expect(preparedOptions[0].requiredToolCalls.validateRequiredToolResult("unraid_get_storage", "current", {})).toBe(true)
    expect(preparedOptions[0].requiredToolCalls.validateToolCallBeforeDispatch("unraid_get_storage", {})).toBeUndefined()
    expect(preparedOptions[0].requiredToolCalls.requiredToolCallsAfterResult("unraid_get_storage", {}, "current")).toEqual([])
    expect(preparedOptions[0].requiredToolCalls.validateTerminalAnswer("current")).toBeUndefined()
    expect(preparedOptions[1].requiredToolCalls).toBeUndefined()
  })

  it("requires a fresh install-state read before answering an explicit owner request", async () => {
    let prepared: any
    const advertisedToolNames = ["sanctuary_get_install_state", "settle"]
    const f = fixture({
      agentName: "sanctuary",
      resolveRelationshipAuthorization: vi.fn(async (coordinates: any) => ({
        subject: { friendId: coordinates.friendId, admissionState: "active" },
        profileId: "sanctuary-owner",
        authorizedContextScopes: ["household.status"],
        advertisedToolNames,
        actor: { friendId: coordinates.friendId },
        authorizeTool: vi.fn(async () => ({ allowed: true })),
      })),
      runTurn: vi.fn(async (options: any) => {
        prepared = await options.prepareRunAgentOptions({
          messages: [],
          currentUserMessages: [{ role: "user", content: options.userMessage }],
          resolvedContext: {},
          runAgentOptions: { toolContext: { signin: async () => undefined } },
        })
        return { response: "", ponderDeferred: false, deliveries: [], deliveryFailures: [] }
      }),
    })

    await f.getOnMessage()({
      updateId: 988,
      messageId: "989",
      userId: "42",
      chatId: "42",
      text: "use sanctuary_get_install_state now. in one compact reply, tell me the runtime package version, packaged bundle version, live bundle version, parity, journal state, ready state, and repair action. don't repeat the answer.",
    })

    expect(prepared.requiredToolCalls.names).toEqual(["sanctuary_get_install_state"])
    expect(prepared.requiredToolCalls.validateRequiredToolResult("sanctuary_get_install_state", JSON.stringify({
      ok: true,
      data: {
        runtimePackageVersion: "0.1.0-alpha.805",
        packagedBundleVersion: "0.1.0-alpha.805",
        liveBundleVersion: "0.1.0-alpha.805",
        parity: "exact",
        mismatchCodes: [],
        journalState: "absent",
        ready: true,
        repair: { actor: "none", action: "none" },
      },
    }), {})).toBe(true)
    expect(prepared.requiredToolCalls.validateTerminalAnswer("Runtime 0.1.0-alpha.799, packaged 0.1.0-alpha.799, live 0.1.0-alpha.799, parity exact, journal absent, ready true, repair none.")).toMatch(/fresh install-state result/iu)
    expect(prepared.requiredToolCalls.validateTerminalAnswer("Runtime 0.1.0-alpha.805, packaged 0.1.0-alpha.805, live 0.1.0-alpha.805, parity exact, journal absent, ready true, repair none.")).toBeUndefined()
  })

  it("composes whole-status reads with stale Docker Care verification without duplicate notification reads", async () => {
    let prepared: any
    const advertisedToolNames = ["query_active_work", "query_cares", "unraid_get_system", "unraid_list_containers", "unraid_get_storage", "unraid_get_notifications", "sanctuary_get_download_queue", "care_manage", "settle"]
    const staleCare = {
      id: "care-docker", label: "stale", why: "stale", kind: "system", status: "active", salience: "critical", steward: "mine",
      relatedFriendIds: [], relatedAgentIds: [], relatedObligationIds: [], relatedEpisodeIds: [], currentRisk: "stale", nextCheckAt: "2026-09-01T07:45:00.000Z",
      incidentBindings: [{ source: "sanctuary-health::Docker_critical_image_disk_utilization", incidentKey: "docker-image-disk-100pct-20260831T1427Z", classifiedRevision: "a".repeat(64) }],
      createdAt: "2026-08-31T14:27:00.000Z", updatedAt: "2026-09-01T07:40:00.000Z",
    }
    const f = fixture({
      agentName: "sanctuary",
      resolveRelationshipAuthorization: vi.fn(async (coordinates: any) => ({
        subject: { friendId: coordinates.friendId, admissionState: "active" }, profileId: "sanctuary-owner", authorizedContextScopes: ["household.status"], advertisedToolNames,
        actor: { friendId: coordinates.friendId }, authorizeTool: vi.fn(async () => ({ allowed: true })),
      })),
      runTurn: vi.fn(async (options: any) => {
        prepared = await options.prepareRunAgentOptions({
          messages: [], currentUserMessages: [{ role: "user", content: options.userMessage }], resolvedContext: {},
          activeCares: [staleCare], careEvidenceNow: Date.parse("2026-09-01T08:00:00.000Z"), runAgentOptions: { toolContext: { signin: async () => undefined } },
        })
        return { response: "", ponderDeferred: false, deliveries: [], deliveryFailures: [] }
      }),
    })

    await f.getOnMessage()({ updateId: 986, messageId: "987", userId: "42", chatId: "42", text: "Everything good?" })

    expect(prepared.requiredToolCalls.names).toEqual(["query_active_work", "query_cares", "unraid_get_system", "unraid_list_containers", "unraid_get_storage", "unraid_get_notifications", "sanctuary_get_download_queue"])
    expect(prepared.requiredToolCalls.names.filter((name: string) => name === "unraid_get_notifications")).toHaveLength(1)
    expect(prepared.requiredToolCalls.validateToolCallBeforeDispatch("care_manage", { action: "resolve", id: staleCare.id })).toMatch(/notifications/iu)
    expect(prepared.requiredToolCalls.validateTerminalAnswer("Docker image utilization needs a fresh check.")).toBeUndefined()
    const notifications = JSON.stringify({ ok: true, data: { truncated: false, unacknowledged: [{
      id: "docker-active", createdAt: "2026-09-01T07:55:00.000Z", severity: "warning",
      title: "Docker image disk utilization high", summary: "Docker image disk is critically high", degraded: false,
    }] } })
    expect(prepared.requiredToolCalls.validateRequiredToolResult("unraid_get_notifications", notifications, {})).toBe(true)
    expect(prepared.requiredToolCalls.requiredToolCallsAfterResult("unraid_get_notifications", {}, notifications)).toEqual(["care_manage"])
    expect(prepared.requiredToolCalls.validateRequiredToolResult("other", "{}", {})).toBe(true)
    expect(prepared.requiredToolCalls.validateTerminalAnswer("Everything else is currently healthy. A fresh Unraid notification reports high Docker image disk utilization.")).toBeUndefined()
    expect(prepared.requiredToolCalls.retryMessage).toContain('"action":"upsert_incident"')
  })

  it.each([
    ["sanctuary", "sanctuary-household"],
    ["other-agent", "sanctuary-owner"],
  ])("does not activate the storage obligation for agent %s with profile %s", async (agentName, profileId) => {
    const preparedOptions: any[] = []
    const f = fixture({
      agentName,
      resolveRelationshipAuthorization: vi.fn(async (coordinates: any) => ({
        subject: { friendId: coordinates.friendId, admissionState: "active" },
        profileId,
        authorizedContextScopes: ["household.status"],
        advertisedToolNames: ["unraid_get_storage", "sanctuary_get_media_optimization", "settle"],
        actor: { friendId: coordinates.friendId },
        authorizeTool: vi.fn(async () => ({ allowed: true })),
      })),
      runTurn: vi.fn(async (options: any) => {
        preparedOptions.push(await options.prepareRunAgentOptions({
          messages: [],
          currentUserMessages: [{ role: "user", content: options.userMessage }],
          resolvedContext: {},
          runAgentOptions: { toolContext: { signin: async () => undefined } },
        }))
        return { response: "", ponderDeferred: false, deliveries: [], deliveryFailures: [] }
      }),
    })

    await f.getOnMessage()({ updateId: 984, messageId: "985", userId: "42", chatId: "42", text: "What's using all the space, and can we make it smaller?" })

    expect(preparedOptions[0].requiredToolCalls).toBeUndefined()
  })

  it("turns the exact exhausted-credit live evidence into one household download reply", async () => {
    const queueError = "SAB queue verification credential is unavailable"
    const rawNotification = "Astraweb prepaid credit exhausted. Usenet indexer has been disabled."
    const sanctuary = {
      getDownloadQueue: vi.fn(async () => { throw new Error(queueError) }),
      getNotifications: vi.fn(async () => ({ notifications: [rawNotification, rawNotification] })),
    }
    const noisyDraft = "Astraweb prepaid credit is exhausted, and the SABnzbd auth-check failed. Sonarr/Radarr and Deluge are now producing dead-letter events. Usenet indexer has been disabled. Top up at https://www.astraweb.com/login. Should I keep watching, or will you top it up?"
    const canonical = "Downloads are paused to protect your prepaid credit. Top it up here: https://www.astraweb.com/login. Tell me when you’re done, and I’ll resume downloads and verify one finishes. Or tell me a reminder time, like “tomorrow at 9.”"
    const runTurn = vi.fn(async (options: any) => {
      const queueTool = resolveToolDefinition("sanctuary_get_download_queue")!
      const notificationTool = resolveToolDefinition("unraid_get_notifications")!
      await expect(queueTool.handler({}, { sanctuary } as any)).rejects.toThrow(queueError)
      expect(JSON.parse(await notificationTool.handler({}, { sanctuary } as any))).toEqual({ notifications: [rawNotification, rawNotification] })
      await options.deliverySink.onDelivery({ kind: "settle", text: noisyDraft })
      return { response: noisyDraft, ponderDeferred: false, deliveries: [{ kind: "settle", text: noisyDraft }], deliveryFailures: [] }
    })
    const f = fixture({ agentName: "sanctuary", runTurn })

    await f.getOnMessage()({ updateId: 759, messageId: "760", userId: "42", chatId: "42", text: "Why aren't my shows downloading?" })

    expect(sanctuary.getDownloadQueue).toHaveBeenCalledOnce()
    expect(sanctuary.getNotifications).toHaveBeenCalledOnce()
    expect(f.api.request).toHaveBeenCalledWith("sendMessage", expect.objectContaining({ text: canonical }), undefined)
    const sent = JSON.stringify((f.api.request as any).mock.calls)
    expect(sent).not.toMatch(/SABnzbd|Sonarr|Radarr|Deluge|auth-check|dead-letter|indexer has been disabled|keep watching/iu)
  })

  it.each([
    ["another agent", "slugger", "Why aren't my shows downloading?", "Credit is exhausted. Top up at https://www.astraweb.com/login."],
    ["another question", "sanctuary", "What is Astraweb?", "Credit is exhausted. Top up at https://www.astraweb.com/login."],
    ["no locked link", "sanctuary", "Why aren't my shows downloading?", "The prepaid credit appears exhausted."],
    ["no credit conclusion", "sanctuary", "Why aren't my shows downloading?", "Your account is at https://www.astraweb.com/login."],
    ["healthy credit", "sanctuary", "Why aren't my shows downloading?", "Your credit is healthy; manage it at https://www.astraweb.com/login."],
    ["no credit problem", "sanctuary", "Why aren't my shows downloading?", "There is no credit problem; manage it at https://www.astraweb.com/login."],
    ["credit not empty", "sanctuary", "Why aren't my shows downloading?", "Your credit is not empty; manage it at https://www.astraweb.com/login."],
  ])("passes through download-adjacent replies for %s", async (_label, agentName, userMessage, reply) => {
    const f = fixture({
      agentName,
      runTurn: vi.fn(async (options: any) => {
        await options.deliverySink.onDelivery({ kind: "settle", text: reply })
        return { response: reply, ponderDeferred: false, deliveries: [{ kind: "settle", text: reply }], deliveryFailures: [] }
      }),
    })

    await f.getOnMessage()({ updateId: 761, messageId: "762", userId: "42", chatId: "42", text: userMessage })

    expect(f.api.request).toHaveBeenCalledWith("sendMessage", expect.objectContaining({ text: reply }), undefined)
  })

  it("preserves a compliant personality-bearing answer to the exact download question", async () => {
    const reply = "Small household drama: downloads are paused to protect your prepaid credit. Top up here: https://www.astraweb.com/login. Tell me when you’re done; I’ll resume downloads and verify a download finishes. If later is better, tell me a reminder time—“tomorrow at 9” works."
    const f = fixture({
      agentName: "sanctuary",
      runTurn: vi.fn(async (options: any) => {
        await options.deliverySink.onDelivery({ kind: "settle", text: reply })
        return { response: reply, ponderDeferred: false, deliveries: [{ kind: "settle", text: reply }], deliveryFailures: [] }
      }),
    })

    await f.getOnMessage()({ updateId: 763, messageId: "764", userId: "42", chatId: "42", text: "Why aren't my shows downloading?" })

    expect(f.api.request).toHaveBeenCalledWith("sendMessage", expect.objectContaining({ text: reply }), undefined)
  })

  it("derives one canonical opaque subject from bot, user, and chat identity", () => {
    const identityKey = "k".repeat(43)
    const baseline = opaqueTelegramSubject(identityKey, "bot-a", "42", "43")
    expect(baseline).toMatch(/^tg_[A-Za-z0-9_-]{43}$/u)
    expect(opaqueTelegramSubject(identityKey, "bot-b", "42", "43")).not.toBe(baseline)
    expect(opaqueTelegramSubject(identityKey, "bot-a", "44", "43")).not.toBe(baseline)
    expect(opaqueTelegramSubject(identityKey, "bot-a", "42", "45")).not.toBe(baseline)
  })

  it("selects an explicit tokenless Sanctuary authority transport without changing direct agents", async () => {
    const api = { request: vi.fn(), stop: vi.fn() }
    const settleTransport = vi.fn(async () => undefined)
    const metadataForUpdate = vi.fn(() => null)
    let pollOptions: any
    const app = createTelegramSenseApp({
      ownerSession: butlerOwnerSession,
      agentName: "sanctuary",
      credentials: { botId: "777", authorizedUserId: "42", authorizedChatId: "42" },
      authorityTransport: { api, settleTransport, downloadFile: vi.fn(), admitChat: vi.fn(), revokeChat: vi.fn(), metadataForUpdate },
      identityKey: "k".repeat(43),
      _agentRoot: fs.mkdtempSync(path.join(os.tmpdir(), "telegram-gateway-routing-")),
      productContext: {} as never,
      acceptanceMarker: () => null,
      migrateIdentity: async () => undefined,
      offsetStore: { load: () => 0, save: vi.fn() },
      createLongPoll: (options) => {
        pollOptions = options
        return { pollOnce: vi.fn(), run: vi.fn(), stop: vi.fn() }
      },
    })
    expect(pollOptions.api).toBe(api)
    expect(pollOptions.settleTransport).toBe(settleTransport)
    expect(pollOptions.transportMetadata).toBe(metadataForUpdate)
    await app.stop()
    expect(api.stop).toHaveBeenCalledOnce()

    expect(() => createTelegramSenseApp({
      ownerSession: butlerOwnerSession,
      agentName: "sanctuary",
      credentials: { authorizedUserId: "42", authorizedChatId: "42" },
      identityKey: "k".repeat(43),
    })).toThrow(/gateway transport/u)
    expect(() => createTelegramSenseApp({
      ownerSession: butlerOwnerSession,
      agentName: "sanctuary",
      credentials: { botToken: "resident-secret", botId: "777", authorizedUserId: "42", authorizedChatId: "42" },
      authorityTransport: { api, settleTransport, downloadFile: vi.fn(), admitChat: vi.fn(), revokeChat: vi.fn(), metadataForUpdate: vi.fn(() => null) },
      identityKey: "k".repeat(43),
    })).toThrow(/token/u)
    expect(() => createTelegramSenseApp({
      agentName: "slugger",
      credentials: { botId: "777", authorizedUserId: "42", authorizedChatId: "42" },
      authorityTransport: { api, settleTransport, downloadFile: vi.fn(), admitChat: vi.fn(), revokeChat: vi.fn(), metadataForUpdate: vi.fn(() => null) },
      identityKey: "k".repeat(43),
    })).toThrow(/product opens no gateway/u)
  })

  it("rejects unsupported receipt MAC values and invalid acceptance scenario handles", () => {
    expect(butlerTelegramReceiptMac("k".repeat(43), { omitted: undefined }))
      .toBe(butlerTelegramReceiptMac("k".repeat(43), {}))
    expect(() => butlerTelegramReceiptMac("k".repeat(43), { unsupported: () => undefined })).toThrow("unsupported value")
    expect(() => createTelegramSenseApp({
      ownerSession: butlerOwnerSession,
      agentName: "sanctuary", credentials: { botToken: "test-token", authorizedUserId: "42", authorizedChatId: "42" },
      identityKey: "k".repeat(43), _agentRoot: fs.mkdtempSync(path.join(os.tmpdir(), "telegram-invalid-marker-")), productContext: {} as never,
      acceptanceMarker: () => ({ scenarioHandleDigest: "invalid" }),
    })).toThrow("scenario handle is invalid")
  })

  it("renders every dropped-update acceptance binding shape from request-time marker state", async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "telegram-drop-meta-"))
    let marker: { scenarioHandleDigest: string; label?: string } | null = null
    let acceptanceEventMeta!: (update: any, distinct: boolean) => Record<string, unknown>
    const app = createTelegramSenseApp({
      ownerSession: butlerOwnerSession,
      agentName: "sanctuary", credentials: { botToken: "test-token", authorizedUserId: "42", authorizedChatId: "42" },
      identityKey: "k".repeat(43), _agentRoot: root, productContext: {} as never, acceptanceMarker: () => marker,
      migrateIdentity: async () => undefined, api: { request: vi.fn(async () => ({ message_id: 71 })), stop: vi.fn() }, offsetStore: { load: () => 0, save: vi.fn() },
      createLongPoll: (options) => { acceptanceEventMeta = options.acceptanceEventMeta!; return { pollOnce: vi.fn(), run: vi.fn(), stop: vi.fn() } },
      approvalRuntime: {
        transport: { sendApproval: vi.fn(), handleUpdate: vi.fn(), recoverDecisionAttempt: vi.fn(), reconcileExpired: vi.fn(), terminalizeOrphaned: vi.fn(), terminalizeRecovered: vi.fn(), listPendingDeliveries: vi.fn(() => []) },
        coordinator: vi.fn(), recover: vi.fn(), close: vi.fn(),
      } as never,
      _createInteractiveControl: (() => ({ socketPath: "unused", start: vi.fn(), stop: vi.fn() })) as never,
    })
    try {
      expect(acceptanceEventMeta(undefined, false)).toEqual({})
      marker = { scenarioHandleDigest: "a".repeat(64) }
      expect(acceptanceEventMeta(undefined, false)).toEqual({ scenarioHandleDigest: marker.scenarioHandleDigest })
      expect(acceptanceEventMeta({ callback_query: { message: { message_id: 7 } } }, false)).toEqual({ scenarioHandleDigest: marker.scenarioHandleDigest })
      expect(acceptanceEventMeta({ update_id: 1, message: { message_id: 7, from: { id: 42 } } }, false)).toMatchObject({ senderDistinct: false, scenarioHandleDigest: marker.scenarioHandleDigest })
      expect(() => acceptanceEventMeta({ update_id: 1, message: { message_id: 7, from: { id: 99 } } }, false)).toThrow("classification mismatch")
      marker = { scenarioHandleDigest: "b".repeat(64), label: "unit-16d-whats-up" }
      expect(acceptanceEventMeta({ update_id: 2, message: { message_id: 8, from: { id: 99 } } }, true)).toMatchObject({ senderDistinct: true })
      await app.sendProactive("activate owner")
      expect(acceptanceEventMeta(undefined, false)).toMatchObject({ acceptanceAuditOwnerDigest: expect.any(String) })
    } finally {
      await app.stop()
      fs.rmSync(root, { recursive: true, force: true })
    }
  })

  it("uses the packaged marker reader when no acceptance-marker override is supplied", () => {
    let acceptanceEventMeta!: (update: any, distinct: boolean) => Record<string, unknown>
    const app = createTelegramSenseApp({
      agentName: "slugger", credentials: { botToken: "test-token", authorizedUserId: "42", authorizedChatId: "42" }, identityKey: "k".repeat(43),
      api: { request: vi.fn(), stop: vi.fn() }, offsetStore: { load: () => 0, save: vi.fn() },
      createLongPoll: (options) => { acceptanceEventMeta = options.acceptanceEventMeta!; return { pollOnce: vi.fn(), run: vi.fn(), stop: vi.fn() } },
      runTurn: vi.fn(async () => ({ response: "", deliveries: [], deliveryFailures: [], ponderDeferred: false })),
    })
    expect(acceptanceEventMeta(undefined, false)).toEqual({})
    void app.stop()
  })

  it("keeps default Sanctuary useful without a marker and dynamically acquires audit ownership when one appears", async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "telegram-normal-sanctuary-"))
    let marker: { scenarioHandleDigest: string } | null = null
    let onMessage!: (message: TelegramInboundMessage) => Promise<void>
    const api: TelegramBotApi = { request: vi.fn(async () => ({ message_id: 71 })), stop: vi.fn() }
    const run = vi.fn(async (options: any) => {
      await options.deliverySink.onDelivery({ kind: "settle", text: "Sanctuary is healthy." })
      return { response: "Sanctuary is healthy.", ponderDeferred: false, deliveries: [], deliveryFailures: [] }
    })
    const approvalRuntime = {
      transport: { sendApproval: vi.fn(), handleUpdate: vi.fn(), recoverDecisionAttempt: vi.fn(), reconcileExpired: vi.fn(), terminalizeOrphaned: vi.fn(), terminalizeRecovered: vi.fn(), listPendingDeliveries: vi.fn(() => []) },
      coordinator: vi.fn(), recover: vi.fn(), close: vi.fn(),
    }
    const app = createTelegramSenseApp({
      ownerSession: butlerOwnerSession,
      agentName: "sanctuary",
      credentials: { botToken: "test-token", authorizedUserId: "42", authorizedChatId: "42" },
      identityKey: "k".repeat(43),
      _agentRoot: root,
      productContext: {} as never,
      _runTurn: run,
      acceptanceMarker: () => marker,
      migrateIdentity: async () => undefined,
      api,
      offsetStore: { load: () => 0, save: vi.fn() },
      inboxStore: { load: vi.fn(() => []), capture: vi.fn(() => true), claim: vi.fn(() => true), complete: vi.fn(), quarantineStranded: vi.fn(() => []), loadIndeterminate: vi.fn(() => []), acknowledgeIndeterminateWarning: vi.fn(() => true) },
      createLongPoll: (options) => { onMessage = options.onMessage; return { pollOnce: vi.fn(), run: vi.fn(), stop: vi.fn() } },
      approvalRuntime: approvalRuntime as never,
    })
    try {
      await onMessage({ updateId: 1, messageId: "2", userId: "42", chatId: "42", text: "hello" })
      expect(api.request).toHaveBeenCalledWith("sendMessage", { chat_id: "42", text: "Sanctuary is healthy.", parse_mode: "HTML" }, undefined)
      expect(fs.existsSync(path.join(root, TELEGRAM_ACCEPTANCE_AUDIT_RELATIVE_PATH))).toBe(false)
      marker = { scenarioHandleDigest: "a".repeat(64) }
      await onMessage({ updateId: 3, messageId: "4", userId: "42", chatId: "42", text: "hello again" })
      const events = verifyTelegramAuditLedger({
        ledgerRaw: fs.readFileSync(path.join(root, TELEGRAM_ACCEPTANCE_AUDIT_RELATIVE_PATH), "utf8"),
        headRaw: fs.readFileSync(path.join(root, TELEGRAM_ACCEPTANCE_AUDIT_HEAD_RELATIVE_PATH), "utf8"),
        identityKey: "k".repeat(43),
      })
      expect(events.map(({ event }) => event)).toEqual(expect.arrayContaining(["senses.telegram_turn_start", "senses.telegram_turn_end"]))
      const firstScenarioRows = events.length
      marker = { scenarioHandleDigest: "b".repeat(64) }
      await onMessage({ updateId: 5, messageId: "6", userId: "42", chatId: "42", text: "direct second scenario" })
      const directRotation = verifyTelegramAuditLedger({
        ledgerRaw: fs.readFileSync(path.join(root, TELEGRAM_ACCEPTANCE_AUDIT_RELATIVE_PATH), "utf8"),
        headRaw: fs.readFileSync(path.join(root, TELEGRAM_ACCEPTANCE_AUDIT_HEAD_RELATIVE_PATH), "utf8"),
        identityKey: "k".repeat(43),
      })
      expect(directRotation.length).toBeGreaterThan(firstScenarioRows)
      expect(new Set(directRotation.map(({ meta }) => meta.scenarioHandleDigest).filter(Boolean))).toEqual(new Set(["a".repeat(64), "b".repeat(64)]))
      marker = null
      await onMessage({ updateId: 7, messageId: "8", userId: "42", chatId: "42", text: "ordinary again" })
      expect(verifyTelegramAuditLedger({
        ledgerRaw: fs.readFileSync(path.join(root, TELEGRAM_ACCEPTANCE_AUDIT_RELATIVE_PATH), "utf8"),
        headRaw: fs.readFileSync(path.join(root, TELEGRAM_ACCEPTANCE_AUDIT_HEAD_RELATIVE_PATH), "utf8"),
        identityKey: "k".repeat(43),
      })).toHaveLength(directRotation.length)
      marker = { scenarioHandleDigest: "c".repeat(64) }
      await onMessage({ updateId: 9, messageId: "10", userId: "42", chatId: "42", text: "third scenario" })
      const bothScenarios = verifyTelegramAuditLedger({
        ledgerRaw: fs.readFileSync(path.join(root, TELEGRAM_ACCEPTANCE_AUDIT_RELATIVE_PATH), "utf8"),
        headRaw: fs.readFileSync(path.join(root, TELEGRAM_ACCEPTANCE_AUDIT_HEAD_RELATIVE_PATH), "utf8"),
        identityKey: "k".repeat(43),
      })
      expect(bothScenarios.length).toBeGreaterThan(directRotation.length)
      expect(new Set(bothScenarios.map(({ meta }) => meta.scenarioHandleDigest).filter(Boolean))).toEqual(new Set(["a".repeat(64), "b".repeat(64), "c".repeat(64)]))
    } finally {
      await app.stop()
      fs.rmSync(root, { recursive: true, force: true })
    }
  })

  it("fails closed when an active acceptance scenario drifts after ownership is acquired", async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "telegram-scenario-drift-"))
    let scenario = "a".repeat(64)
    let onMessage!: (message: TelegramInboundMessage) => Promise<void>
    const api = { request: vi.fn(async () => ({ message_id: 71 })), stop: vi.fn() }
    const approvalRuntime = {
      transport: { sendApproval: vi.fn(), handleUpdate: vi.fn(), recoverDecisionAttempt: vi.fn(), reconcileExpired: vi.fn(), terminalizeOrphaned: vi.fn(), terminalizeRecovered: vi.fn(), listPendingDeliveries: vi.fn(() => []) },
      coordinator: vi.fn(), recover: vi.fn(), close: vi.fn(),
    }
    const app = createTelegramSenseApp({
      ownerSession: butlerOwnerSession,
      agentName: "sanctuary",
      credentials: { botToken: "test-token", authorizedUserId: "42", authorizedChatId: "42" },
      identityKey: "k".repeat(43), _agentRoot: root, acceptanceReceiptRoot: root,
      productContext: {} as never,
      acceptanceMarker: () => ({ scenarioHandleDigest: scenario }), migrateIdentity: async () => undefined,
      _runTurn: async (options) => {
        scenario = "b".repeat(64)
        await options.deliverySink.onDelivery({ kind: "settle", text: "must not escape" })
        return { response: "must not escape", ponderDeferred: false, deliveries: [], deliveryFailures: [] }
      },
      api,
      offsetStore: { load: () => 0, save: vi.fn() },
      createLongPoll: (options) => { onMessage = options.onMessage; return { pollOnce: vi.fn(), run: vi.fn(), stop: vi.fn() } },
      approvalRuntime: approvalRuntime as never,
    })
    await expect(onMessage({ updateId: 1, messageId: "2", userId: "42", chatId: "42", text: "hello" }))
      .rejects.toThrow("scenario ownership drift")
    expect(sent(api.request)).toEqual([])
    await expect(app.stop()).rejects.toThrow("scenario ownership drift")
    fs.rmSync(root, { recursive: true, force: true })
  })

  it("fails closed when an acceptance scenario appears during an ordinary in-flight effect", async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "telegram-scenario-appears-"))
    let marker: { scenarioHandleDigest: string } | null = null
    let onMessage!: (message: TelegramInboundMessage) => Promise<void>
    let releaseTurn!: () => void
    let announceTurnStarted!: () => void
    const turnStarted = new Promise<void>((resolve) => { announceTurnStarted = resolve })
    const turnGate = new Promise<void>((resolve) => { releaseTurn = resolve })
    const api = { request: vi.fn(async () => ({ message_id: 71 })), stop: vi.fn() }
    const approvalRuntime = {
      transport: { sendApproval: vi.fn(), handleUpdate: vi.fn(), recoverDecisionAttempt: vi.fn(), reconcileExpired: vi.fn(), terminalizeOrphaned: vi.fn(), terminalizeRecovered: vi.fn(), listPendingDeliveries: vi.fn(() => []) },
      coordinator: vi.fn(), recover: vi.fn(), close: vi.fn(),
    }
    const app = createTelegramSenseApp({
      ownerSession: butlerOwnerSession,
      agentName: "sanctuary",
      credentials: { botToken: "test-token", authorizedUserId: "42", authorizedChatId: "42" },
      identityKey: "k".repeat(43), _agentRoot: root, acceptanceReceiptRoot: root,
      productContext: {} as never, acceptanceMarker: () => marker, migrateIdentity: async () => undefined,
      _runTurn: async (options) => {
        announceTurnStarted()
        await turnGate
        await options.deliverySink.onDelivery({ kind: "settle", text: "must not escape" })
        return { response: "must not escape", ponderDeferred: false, deliveries: [], deliveryFailures: [] }
      },
      api, offsetStore: { load: () => 0, save: vi.fn() },
      createLongPoll: (options) => { onMessage = options.onMessage; return { pollOnce: vi.fn(), run: vi.fn(), stop: vi.fn() } },
      approvalRuntime: approvalRuntime as never,
    })
    try {
      const turn = onMessage({ updateId: 1, messageId: "2", userId: "42", chatId: "42", text: "hello" })
      await turnStarted
      marker = { scenarioHandleDigest: "a".repeat(64) }
      releaseTurn()
      await expect(turn).rejects.toThrow("acceptance audit verification failed")
      expect(sent(api.request)).toEqual([])
      expect(fs.existsSync(path.join(root, TELEGRAM_ACCEPTANCE_AUDIT_RELATIVE_PATH))).toBe(false)
    } finally {
      await app.stop()
      fs.rmSync(root, { recursive: true, force: true })
    }
  })

  it("pins one scenario read before the initial barrier so marker races cannot acquire an unaudited owner", async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "telegram-scenario-pin-race-"))
    const scenarioHandleDigest = "a".repeat(64)
    let markerReadCount = 0
    let onMessage!: (message: TelegramInboundMessage) => Promise<void>
    const runTurn = vi.fn()
    const api = { request: vi.fn(async () => ({ message_id: 71 })), stop: vi.fn() }
    const approvalRuntime = {
      transport: { sendApproval: vi.fn(), handleUpdate: vi.fn(), recoverDecisionAttempt: vi.fn(), reconcileExpired: vi.fn(), terminalizeOrphaned: vi.fn(), terminalizeRecovered: vi.fn(), listPendingDeliveries: vi.fn(() => []) },
      coordinator: vi.fn(), recover: vi.fn(), close: vi.fn(),
    }
    const app = createTelegramSenseApp({
      ownerSession: butlerOwnerSession,
      agentName: "sanctuary",
      credentials: { botToken: "test-token", authorizedUserId: "42", authorizedChatId: "42" },
      identityKey: "k".repeat(43), _agentRoot: root, acceptanceReceiptRoot: root,
      productContext: {} as never,
      acceptanceMarker: () => (++markerReadCount <= 2 ? null : { scenarioHandleDigest }),
      migrateIdentity: async () => undefined, _runTurn: runTurn,
      api, offsetStore: { load: () => 0, save: vi.fn() },
      createLongPoll: (options) => { onMessage = options.onMessage; return { pollOnce: vi.fn(), run: vi.fn(), stop: vi.fn() } },
      approvalRuntime: approvalRuntime as never,
    })
    try {
      await expect(onMessage({ updateId: 1, messageId: "2", userId: "42", chatId: "42", text: "hello" }))
        .rejects.toThrow("scenario ownership drift")
      expect(markerReadCount).toBe(3)
      expect(runTurn).not.toHaveBeenCalled()
      expect(api.request).not.toHaveBeenCalled()
      expect(fs.existsSync(path.join(root, TELEGRAM_ACCEPTANCE_AUDIT_RELATIVE_PATH))).toBe(false)
    } finally {
      await app.stop()
      fs.rmSync(root, { recursive: true, force: true })
    }
  })

  it("shares exact acceptance leases and rejects identity or scenario conflicts", async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "telegram-shared-audit-"))
    const scenarioHandleDigest = "a".repeat(64)
    const released = vi.fn()
    const apps: ReturnType<typeof createTelegramSenseApp>[] = []
    const create = (identityKey: string, scenario = scenarioHandleDigest) => createTelegramSenseApp({
      ownerSession: butlerOwnerSession,
      agentName: "sanctuary",
      credentials: { botToken: "test-token", authorizedUserId: "42", authorizedChatId: "42" },
      identityKey, _agentRoot: root, acceptanceReceiptRoot: root, productContext: {} as never,
      acceptanceMarker: () => ({ scenarioHandleDigest: scenario }), migrateIdentity: async () => undefined,
      api: { request: vi.fn(), stop: vi.fn() }, offsetStore: { load: () => 0, save: vi.fn() },
      createLongPoll: () => ({ pollOnce: vi.fn(), run: vi.fn(), stop: vi.fn() }),
      approvalRuntime: {
        transport: { sendApproval: vi.fn(), handleUpdate: vi.fn(), recoverDecisionAttempt: vi.fn(), reconcileExpired: vi.fn(), terminalizeOrphaned: vi.fn(), terminalizeRecovered: vi.fn(), listPendingDeliveries: vi.fn(() => []) },
        coordinator: vi.fn(), recover: vi.fn(), close: vi.fn(),
      } as never,
      _createInteractiveControl: (() => ({ socketPath: "unused", start: vi.fn(), stop: vi.fn() })) as never,
      _acceptanceAuditReleaseHook: released,
    })
    try {
      apps.push(create("k".repeat(43)), create("k".repeat(43)), create("k".repeat(43)))
      expect(() => create("j".repeat(43))).toThrow("identity changed while active")
      expect(() => create("k".repeat(43), "b".repeat(64))).toThrow("scenario changed while active")
      await apps[0]!.stop()
      expect(released).not.toHaveBeenCalled()
      await apps[1]!.stop()
      expect(released).not.toHaveBeenCalled()
      await apps[2]!.stop()
      expect(released).toHaveBeenCalledOnce()
    } finally {
      await Promise.allSettled(apps.map((app) => app.stop()))
      fs.rmSync(root, { recursive: true, force: true })
    }
  })

  it("poisons an explicitly owned audit event whose scenario does not match its lease", async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "telegram-event-scenario-drift-"))
    const identityKey = "k".repeat(43)
    const app = createTelegramSenseApp({
      ownerSession: butlerOwnerSession,
      agentName: "sanctuary", credentials: { botToken: "test-token", authorizedUserId: "42", authorizedChatId: "42" },
      identityKey, _agentRoot: root, acceptanceReceiptRoot: root, productContext: {} as never,
      acceptanceMarker: () => ({ scenarioHandleDigest: "a".repeat(64) }), migrateIdentity: async () => undefined,
      api: { request: vi.fn(), stop: vi.fn() }, offsetStore: { load: () => 0, save: vi.fn() },
      createLongPoll: () => ({ pollOnce: vi.fn(), run: vi.fn(), stop: vi.fn() }),
      approvalRuntime: {
        transport: { sendApproval: vi.fn(), handleUpdate: vi.fn(), recoverDecisionAttempt: vi.fn(), reconcileExpired: vi.fn(), terminalizeOrphaned: vi.fn(), terminalizeRecovered: vi.fn(), listPendingDeliveries: vi.fn(() => []) },
        coordinator: vi.fn(), recover: vi.fn(), close: vi.fn(),
      } as never,
      _createInteractiveControl: (() => ({ socketPath: "unused", start: vi.fn(), stop: vi.fn() })) as never,
    })
    const logger = createLogger({ level: "info", sinks: [() => undefined] })
    logger.info({
      event: "senses.telegram_turn_start", component: "senses", message: "wrong scenario", trace_id: "trace",
      meta: { acceptanceAuditOwnerDigest: telegramAcceptanceAuditOwnerDigest(identityKey, "sanctuary", root), scenarioHandleDigest: "b".repeat(64) },
    })
    await expect(app.stop()).rejects.toThrow("Telegram sense cleanup failed")
    fs.rmSync(root, { recursive: true, force: true })
  })

  it("binds interactive control callbacks to the scenario active when each request arrives", async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "telegram-interactive-owner-"))
    let marker: { scenarioHandleDigest: string } | null = null
    let runRequest!: <T>(operation: () => T | Promise<T>) => Promise<T>
    const approvalRuntime = {
      transport: { sendApproval: vi.fn(), handleUpdate: vi.fn(), recoverDecisionAttempt: vi.fn(), reconcileExpired: vi.fn(), terminalizeOrphaned: vi.fn(), terminalizeRecovered: vi.fn(), listPendingDeliveries: vi.fn(() => []) },
      coordinator: vi.fn(), recover: vi.fn(), close: vi.fn(),
    }
    const app = createTelegramSenseApp({
      ownerSession: butlerOwnerSession,
      agentName: "sanctuary",
      credentials: { botToken: "test-token", authorizedUserId: "42", authorizedChatId: "42" },
      identityKey: "k".repeat(43), _agentRoot: root, acceptanceReceiptRoot: root,
      productContext: {} as never, acceptanceMarker: () => marker, migrateIdentity: async () => undefined,
      api: { request: vi.fn(), stop: vi.fn() }, offsetStore: { load: () => 0, save: vi.fn() },
      createLongPoll: () => ({ pollOnce: vi.fn(), run: vi.fn(), stop: vi.fn() }),
      approvalRuntime: approvalRuntime as never,
      _createInteractiveControl: ((options) => {
        runRequest = options.runRequest!
        return { socketPath: path.join(root, "unused.sock"), start: vi.fn(async () => undefined), stop: vi.fn(async () => undefined) }
      }) as never,
    })
    try {
      marker = { scenarioHandleDigest: "a".repeat(64) }
      await runRequest(() => emitNervesEvent({
        component: "senses", event: "senses.telegram_turn_start", message: "interactive scenario A",
        meta: { scenarioHandleDigest: marker!.scenarioHandleDigest },
      }))
      marker = { scenarioHandleDigest: "b".repeat(64) }
      await runRequest(() => emitNervesEvent({
        component: "senses", event: "senses.telegram_turn_start", message: "interactive scenario B",
        meta: { scenarioHandleDigest: marker!.scenarioHandleDigest },
      }))
      const events = verifyTelegramAuditLedger({
        ledgerRaw: fs.readFileSync(path.join(root, TELEGRAM_ACCEPTANCE_AUDIT_RELATIVE_PATH), "utf8"),
        headRaw: fs.readFileSync(path.join(root, TELEGRAM_ACCEPTANCE_AUDIT_HEAD_RELATIVE_PATH), "utf8"),
        identityKey: "k".repeat(43),
      })
      expect(events.map(({ meta }) => meta.scenarioHandleDigest)).toEqual(["a".repeat(64), "b".repeat(64)])
    } finally {
      await app.stop()
      fs.rmSync(root, { recursive: true, force: true })
    }
  })

  it("starts the approval relay door beside the taps and stops it with the poll", async () => {
    const root = fs.mkdtempSync("/tmp/tgr-")
    const approvalRuntime = {
      transport: { sendApproval: vi.fn(), handleUpdate: vi.fn(), recoverDecisionAttempt: vi.fn(), reconcileExpired: vi.fn(), terminalizeOrphaned: vi.fn(), terminalizeRecovered: vi.fn(), listPendingDeliveries: vi.fn(() => []) },
      coordinator: vi.fn(), recover: vi.fn(), close: vi.fn(), relayDeny: vi.fn(),
    }
    const door = { start: vi.fn(async () => undefined), stop: vi.fn(async () => undefined) }
    const createDoor = vi.fn(() => door)
    const app = createTelegramSenseApp({
      ownerSession: butlerOwnerSession,
      agentName: "sanctuary",
      credentials: { botToken: "test-token", authorizedUserId: "42", authorizedChatId: "42" },
      identityKey: "k".repeat(43), _agentRoot: root, acceptanceReceiptRoot: root,
      productContext: {} as never, migrateIdentity: async () => undefined,
      api: { request: vi.fn(), stop: vi.fn() }, offsetStore: { load: () => 0, save: vi.fn() },
      createLongPoll: () => ({ pollOnce: vi.fn(), run: vi.fn(async () => undefined), stop: vi.fn() }),
      approvalRuntime: approvalRuntime as never,
      _createInteractiveControl: (() => ({ socketPath: path.join(root, "unused.sock"), start: vi.fn(async () => undefined), stop: vi.fn(async () => undefined) })) as never,
      _createApprovalRelayDoor: createDoor as never,
    })
    try {
      expect(createDoor).toHaveBeenCalledWith({ agentName: "sanctuary", agentRoot: root, runtime: approvalRuntime })
      await app.run(new AbortController().signal)
      expect(door.start).toHaveBeenCalledOnce()
      expect(door.stop).toHaveBeenCalled()
    } finally {
      await app.stop()
      fs.rmSync(root, { recursive: true, force: true })
    }
  })

  it("records authenticated callback recovery settlement in the live chained ledger", async () => {
    const root = fs.mkdtempSync("/tmp/tgr-")
    const scenarioHandleDigest = "a".repeat(64)
    const identityKey = "k".repeat(43)
    const unsigned = {
      scenarioHandleDigest, approvalId: "approval-1", actionDigest: "1".repeat(64), targetDigest: "2".repeat(64),
      checkpointDigest: "3".repeat(64), suspendedSessionRevisionDigest: "4".repeat(64), messageIdDigest: "5".repeat(64),
      boundAt: 1_000, callbackAt: 1_100, acknowledgementState: "indeterminate_after_restart", accepted: true,
      reason: "accepted", recoveredAt: 1_200, decisionAttemptDigest: "6".repeat(64),
    }
    const meta = { ...unsigned, evidenceMac: telegramApprovalEvidenceMac(identityKey, "telegram.callback_recovery_settled", unsigned) }
    const approvalRuntime = {
      transport: { sendApproval: vi.fn(), handleUpdate: vi.fn(), recoverDecisionAttempt: vi.fn(), reconcileExpired: vi.fn(), terminalizeOrphaned: vi.fn(), terminalizeRecovered: vi.fn(), listPendingDeliveries: vi.fn(() => []) },
      coordinator: vi.fn(),
      recover: vi.fn(async () => { emitNervesEvent({ component: "senses", event: "telegram.callback_recovery_settled", message: "recovered", meta }) }),
      close: vi.fn(),
    }
    const app = createTelegramSenseApp({
      ownerSession: butlerOwnerSession,
      agentName: "sanctuary", credentials: { botToken: "test-token", authorizedUserId: "42", authorizedChatId: "42" },
      identityKey, _agentRoot: root, productContext: {} as never, acceptanceReceiptRoot: root, acceptanceMarker: () => ({ scenarioHandleDigest }),
      migrateIdentity: async () => undefined, api: { request: vi.fn(), stop: vi.fn() }, offsetStore: { load: () => 0, save: vi.fn() },
      createLongPoll: () => ({ pollOnce: vi.fn(), run: vi.fn(), stop: vi.fn() }), approvalRuntime: approvalRuntime as never,
    })
    await app.run()
    await app.stop()
    const events = verifyTelegramAuditLedger({
      ledgerRaw: fs.readFileSync(path.join(root, TELEGRAM_ACCEPTANCE_AUDIT_RELATIVE_PATH), "utf8"),
      headRaw: fs.readFileSync(path.join(root, TELEGRAM_ACCEPTANCE_AUDIT_HEAD_RELATIVE_PATH), "utf8"), identityKey,
    })
    expect(events).toContainEqual(expect.objectContaining({ event: "telegram.callback_recovery_settled", meta }))
    fs.rmSync(root, { recursive: true, force: true })
  })

  it("dynamically binds a lazily activated scenario owner to timer expiry reconciliation", async () => {
    vi.useFakeTimers()
    const root = fs.mkdtempSync("/tmp/tgt-")
    const identityKey = "k".repeat(43)
    let marker: { scenarioHandleDigest: string } | null = null
    let finishPolling!: () => void
    const reconcileExpired = vi.fn(async () => {
      if (!marker) return
      const common = { scenarioHandleDigest: marker.scenarioHandleDigest, approvalId: "approval-1", evidenceMac: "f".repeat(64) }
      emitNervesEvent({ component: "senses", event: "telegram.approval_expiry_observed", message: "expired", meta: { ...common, expiryObservedAt: Date.now() } })
      emitNervesEvent({ component: "senses", event: "telegram.approval_prompt_terminalized", message: "terminal", meta: { ...common, buttonsRemoved: true, terminalizedAt: Date.now() } })
    })
    const approvalRuntime = {
      transport: { sendApproval: vi.fn(), handleUpdate: vi.fn(), recoverDecisionAttempt: vi.fn(), reconcileExpired, terminalizeOrphaned: vi.fn(), terminalizeRecovered: vi.fn(), listPendingDeliveries: vi.fn(() => []) },
      coordinator: vi.fn(), recover: vi.fn(), close: vi.fn(),
    }
    const app = createTelegramSenseApp({
      ownerSession: butlerOwnerSession,
      agentName: "sanctuary", credentials: { botToken: "test-token", authorizedUserId: "42", authorizedChatId: "42" },
      identityKey, _agentRoot: root, productContext: {} as never, acceptanceReceiptRoot: root, acceptanceMarker: () => marker,
      migrateIdentity: async () => undefined, api: { request: vi.fn(), stop: vi.fn() }, offsetStore: { load: () => 0, save: vi.fn() },
      createLongPoll: () => ({ pollOnce: vi.fn(), run: vi.fn(() => new Promise<void>((resolve) => { finishPolling = resolve })), stop: vi.fn() }),
      approvalRuntime: approvalRuntime as never,
      _createInteractiveControl: (() => ({ start: vi.fn(async () => undefined), stop: vi.fn(async () => undefined) })) as never,
    })
    try {
      const running = app.run()
      await vi.waitFor(() => expect(reconcileExpired).toHaveBeenCalledOnce())
      marker = { scenarioHandleDigest: "a".repeat(64) }
      await vi.advanceTimersByTimeAsync(1_000)
      await vi.waitFor(() => expect(reconcileExpired.mock.calls.length).toBeGreaterThanOrEqual(2))
      const events = verifyTelegramAuditLedger({
        ledgerRaw: fs.readFileSync(path.join(root, TELEGRAM_ACCEPTANCE_AUDIT_RELATIVE_PATH), "utf8"),
        headRaw: fs.readFileSync(path.join(root, TELEGRAM_ACCEPTANCE_AUDIT_HEAD_RELATIVE_PATH), "utf8"), identityKey,
      })
      expect(events.map(({ event }) => event)).toEqual(expect.arrayContaining(["telegram.approval_expiry_observed", "telegram.approval_prompt_terminalized"]))
      finishPolling()
      await running
      await app.stop()
    } finally {
      vi.useRealTimers()
      fs.rmSync(root, { recursive: true, force: true })
    }
  })

  it("propagates a live chained-ledger append failure before settlement cleanup", async () => {
    const root = fs.mkdtempSync("/tmp/tgf-")
    const scenarioHandleDigest = "a".repeat(64)
    let runtimeInput: any
    const runtime = {
      transport: { sendApproval: vi.fn(), handleUpdate: vi.fn(), recoverDecisionAttempt: vi.fn(), reconcileExpired: vi.fn(), terminalizeOrphaned: vi.fn(), terminalizeRecovered: vi.fn(), listPendingDeliveries: vi.fn(() => []) },
      coordinator: vi.fn(), recover: vi.fn(), close: vi.fn(),
    }
    const app = createTelegramSenseApp({
      ownerSession: butlerOwnerSession,
      agentName: "sanctuary", credentials: { botToken: "test-token", authorizedUserId: "42", authorizedChatId: "42" },
      identityKey: "k".repeat(43), _agentRoot: root, productContext: {} as never, acceptanceReceiptRoot: root,
      acceptanceMarker: () => ({ scenarioHandleDigest }),
      migrateIdentity: async () => undefined, api: { request: vi.fn(), stop: vi.fn() }, offsetStore: { load: () => 0, save: vi.fn() },
      createLongPoll: () => ({ pollOnce: vi.fn(), run: vi.fn(), stop: vi.fn() }),
      _createApprovalRuntime: ((input: unknown) => { runtimeInput = input; return runtime }) as never,
    })
    const unsigned = {
      scenarioHandleDigest, approvalId: "approval-1", actionDigest: "1".repeat(64), targetDigest: "2".repeat(64),
      checkpointDigest: "3".repeat(64), suspendedSessionRevisionDigest: "4".repeat(64), messageIdDigest: "5".repeat(64),
      boundAt: 1_000, callbackAt: 1_100, acknowledged: true, acknowledgementState: "acknowledged",
      accepted: true, reason: "accepted", decisionAttemptDigest: "6".repeat(64),
    }
    const meta = { ...unsigned, evidenceMac: telegramApprovalEvidenceMac("k".repeat(43), "telegram.callback_settled", unsigned) }
    const ledgerPath = path.join(root, TELEGRAM_ACCEPTANCE_AUDIT_RELATIVE_PATH)
    fs.chmodSync(ledgerPath, 0o400)
    const durableSink = Object.assign(vi.fn(), { barrier: vi.fn(async () => undefined) })
    setRuntimeLogger(createLogger({ sinks: [durableSink] }))
    try {
      expect(runtimeInput.dependencies.acceptanceMarker()).toEqual({ scenarioHandleDigest })
      await expect(runtimeInput.dependencies.commitAcceptanceEvidence("telegram.callback_settled", meta))
        .rejects.toThrow(/EACCES|permission denied/iu)
      await expect(app.stop()).rejects.toThrow("Telegram sense cleanup failed")
    } finally {
      setRuntimeLogger(null)
      fs.chmodSync(ledgerPath, 0o600)
      fs.rmSync(root, { recursive: true, force: true })
    }
  })

  it("durably emits both settlement kinds without a scenario lease and rejects unsupported kinds", async () => {
    const root = fs.mkdtempSync("/tmp/tg-no-lease-commit-")
    let runtimeInput: any
    const runtime = {
      transport: { sendApproval: vi.fn(), handleUpdate: vi.fn(), recoverDecisionAttempt: vi.fn(), reconcileExpired: vi.fn(), terminalizeOrphaned: vi.fn(), terminalizeRecovered: vi.fn(), listPendingDeliveries: vi.fn(() => []) },
      coordinator: vi.fn(), recover: vi.fn(), close: vi.fn(),
    }
    const app = createTelegramSenseApp({
      ownerSession: butlerOwnerSession,
      agentName: "sanctuary", credentials: { botToken: "test-token", authorizedUserId: "42", authorizedChatId: "42" },
      identityKey: "k".repeat(43), _agentRoot: root, productContext: {} as never, acceptanceMarker: () => null,
      migrateIdentity: async () => undefined, api: { request: vi.fn(), stop: vi.fn() }, offsetStore: { load: () => 0, save: vi.fn() },
      createLongPoll: () => ({ pollOnce: vi.fn(), run: vi.fn(), stop: vi.fn() }),
      _createApprovalRuntime: ((input: unknown) => { runtimeInput = input; return runtime }) as never,
      _createInteractiveControl: (() => ({ socketPath: "unused", start: vi.fn(), stop: vi.fn() })) as never,
    })
    const durableSink = Object.assign(vi.fn(), { barrier: vi.fn(async () => undefined) })
    setRuntimeLogger(createLogger({ sinks: [durableSink] }))
    try {
      expect(runtimeInput.dependencies.acceptanceMarker()).toBeNull()
      await runtimeInput.dependencies.commitAcceptanceEvidence("telegram.callback_settled", {})
      await runtimeInput.dependencies.commitAcceptanceEvidence("telegram.callback_recovery_settled", {})
      await expect(runtimeInput.dependencies.commitAcceptanceEvidence("telegram.unsupported", {})).rejects.toThrow("unsupported")
    } finally {
      setRuntimeLogger(null)
      await app.stop()
      fs.rmSync(root, { recursive: true, force: true })
    }
  })

  it("surfaces release-hook failures alone and aggregates them with construction failures", async () => {
    const make = (root: string, failConstruction: boolean) => () => createTelegramSenseApp({
      ownerSession: butlerOwnerSession,
      agentName: "sanctuary", credentials: { botToken: "test-token", authorizedUserId: "42", authorizedChatId: "42" },
      identityKey: "k".repeat(43), _agentRoot: root, productContext: {} as never,
      acceptanceMarker: () => ({ scenarioHandleDigest: "a".repeat(64) }),
      api: { request: vi.fn(), stop: vi.fn() }, offsetStore: { load: () => 0, save: vi.fn() },
      createLongPoll: () => ({ pollOnce: vi.fn(), run: vi.fn(), stop: vi.fn() }),
      _createApprovalRuntime: failConstruction ? (() => { throw new Error("construction failed") }) as never : undefined,
      approvalRuntime: failConstruction ? undefined : {
        transport: { sendApproval: vi.fn(), handleUpdate: vi.fn(), recoverDecisionAttempt: vi.fn(), reconcileExpired: vi.fn(), terminalizeOrphaned: vi.fn(), terminalizeRecovered: vi.fn(), listPendingDeliveries: vi.fn(() => []) },
        coordinator: vi.fn(), recover: vi.fn(), close: vi.fn(),
      } as never,
      _createInteractiveControl: (() => ({ socketPath: "unused", start: vi.fn(), stop: vi.fn() })) as never,
      _acceptanceAuditReleaseHook: () => { throw new Error("release failed") },
    })
    const stopRoot = fs.mkdtempSync("/tmp/tg-release-stop-")
    const constructionRoot = fs.mkdtempSync("/tmp/tg-release-construction-")
    try {
      const app = make(stopRoot, false)()
      await expect(app.stop()).rejects.toThrow("release failed")
      expect(make(constructionRoot, true)).toThrow("construction and audit release failed")
    } finally {
      fs.rmSync(stopRoot, { recursive: true, force: true })
      fs.rmSync(constructionRoot, { recursive: true, force: true })
    }
  })

  it("aggregates poisoned-ledger retirement with release-hook failure", async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "telegram-retirement-errors-"))
    const identityKey = "k".repeat(43)
    const app = createTelegramSenseApp({
      ownerSession: butlerOwnerSession,
      agentName: "sanctuary", credentials: { botToken: "test-token", authorizedUserId: "42", authorizedChatId: "42" },
      identityKey, _agentRoot: root, acceptanceReceiptRoot: root, productContext: {} as never,
      acceptanceMarker: () => ({ scenarioHandleDigest: "a".repeat(64) }), migrateIdentity: async () => undefined,
      api: { request: vi.fn(), stop: vi.fn() }, offsetStore: { load: () => 0, save: vi.fn() },
      createLongPoll: () => ({ pollOnce: vi.fn(), run: vi.fn(), stop: vi.fn() }),
      approvalRuntime: {
        transport: { sendApproval: vi.fn(), handleUpdate: vi.fn(), recoverDecisionAttempt: vi.fn(), reconcileExpired: vi.fn(), terminalizeOrphaned: vi.fn(), terminalizeRecovered: vi.fn(), listPendingDeliveries: vi.fn(() => []) },
        coordinator: vi.fn(), recover: vi.fn(), close: vi.fn(),
      } as never,
      _createInteractiveControl: (() => ({ socketPath: "unused", start: vi.fn(), stop: vi.fn() })) as never,
      _acceptanceAuditReleaseHook: () => { throw new Error("release failed") },
    })
    const logger = createLogger({ level: "info", sinks: [() => undefined] })
    logger.info({
      event: "senses.telegram_turn_start", component: "senses", message: "wrong scenario", trace_id: "trace",
      meta: { acceptanceAuditOwnerDigest: telegramAcceptanceAuditOwnerDigest(identityKey, "sanctuary", root), scenarioHandleDigest: "b".repeat(64) },
    })
    try {
      await expect(app.stop()).rejects.toThrow("Telegram sense cleanup failed")
    } finally {
      fs.rmSync(root, { recursive: true, force: true })
    }
  })

  it("maps one authorized private update into the shared Telegram turn and delivery route", async () => {
    const f = fixture()
    await f.getOnMessage()({ updateId: 9, messageId: "10", userId: "42", chatId: "42", text: "health?" })

    expect(f.runTurn).toHaveBeenCalledWith(expect.objectContaining({
      agentName: "slugger",
      channel: "telegram",
      sessionKey: expect.stringMatching(/^telegram:tg_[A-Za-z0-9_-]{43}$/u),
      friendId: expect.stringMatching(/^telegram-user:tg_[A-Za-z0-9_-]{43}$/u),
      identity: {
        provider: "telegram-user",
        externalId: expect.stringMatching(/^tg_[A-Za-z0-9_-]{43}$/u),
        displayName: expect.stringMatching(/^Telegram user tg_[A-Za-z0-9_-]{43}$/u),
      },
      userMessage: "health?",
    }))
    expect(f.api.request).toHaveBeenCalledWith("sendMessage", {
      chat_id: "42",
      text: "All systems nominal.",
      parse_mode: "HTML",
    }, undefined)
  })

  it("journals an authorized reply before sending and does not resend an accepted retry", async () => {
    const f = fixture()
    const inbound = { updateId: 91, messageId: "92", userId: "42", chatId: "42", text: "health?" }

    await f.getOnMessage()(inbound)
    // Telegram redelivering the same update: its turn already has an outcome, so it does not run again.
    await f.getOnMessage()(inbound)

    expect(f.runTurn).toHaveBeenCalledTimes(1)
    expect(sent(f.api.request)).toHaveLength(1)
    const journalRoot = path.join(f.agentRoot, "state", "telegram", "effects")
    const artifacts = fs.readdirSync(journalRoot).filter((name) => name.endsWith(".json"))
    expect(artifacts).toHaveLength(1)
    const artifact = JSON.parse(fs.readFileSync(path.join(journalRoot, artifacts[0]!), "utf8"))
    expect(artifact).toMatchObject({
      idempotencyKey: expect.stringMatching(/^turn:tg_[A-Za-z0-9_-]{43}:91:delivery:0$/u),
      authorClass: "butler",
      effect: { kind: "text", text: "All systems nominal." },
      parts: [{ state: "accepted", messageId: 71 }],
    })
  })

  it("requires the real relationship authority before preparing and again before sending", async () => {
    const denied = fixture({ authorizeEffect: vi.fn(() => ({ allowed: false, reason: "revoked" })) })
    await expect(denied.getOnMessage()({ updateId: 911, messageId: "912", userId: "42", chatId: "42", text: "health?" })).rejects.toThrow("revoked")
    expect(sent(denied.api.request)).toEqual([])
    expect(fs.existsSync(path.join(denied.agentRoot, "state", "telegram", "effects"))).toBe(false)

    const phases: string[] = []
    const allowed = fixture({ authorizeEffect: vi.fn((input: any) => { phases.push(input.phase); return { allowed: true, receiptId: `actual-${input.phase}`, expiresAt: "2099-01-01T00:00:00.000Z", transport: { chatId: "42" } } }) })
    await allowed.getOnMessage()({ updateId: 913, messageId: "914", userId: "42", chatId: "42", text: "health?" })
    expect(phases).toEqual(["prepare", "send"])
    const file = fs.readdirSync(path.join(allowed.agentRoot, "state", "telegram", "effects"))[0]!
    expect(JSON.parse(fs.readFileSync(path.join(allowed.agentRoot, "state", "telegram", "effects", file), "utf8")).authorizationReceiptId).toBe("actual-send")
  })

  it("records every accepted Telegram chunk as a Butler-authored session artifact", async () => {
    let sessionPath = ""
    const f = fixture({
      runTurn: vi.fn(async (options: any) => {
        sessionPath = path.join(f.agentRoot, "state", "sessions", options.friendId, "telegram", "turn.json")
        fs.mkdirSync(path.dirname(sessionPath), { recursive: true })
        fs.writeFileSync(sessionPath, JSON.stringify({
          version: 2,
          events: [{
            id: "evt-000001", sequence: 1, role: "assistant", content: "A useful answer.", name: null, toolCallId: null, toolCalls: [], attachments: [],
            time: { authoredAt: null, authoredAtSource: "local", observedAt: null, observedAtSource: "local", recordedAt: "2026-08-29T17:00:00.000Z", recordedAtSource: "save" },
            relations: { replyToEventId: null, threadRootEventId: null, references: [], toolCallId: null, supersedesEventId: null, redactsEventId: null },
            provenance: { captureKind: "live", legacyVersion: null, sourceMessageIndex: null },
          }],
          projection: { eventIds: ["evt-000001"], trimmed: false, maxTokens: null, contextMargin: null, inputTokens: null, projectedAt: null },
          lastUsage: null,
          state: { mustResolveBeforeHandoff: false, lastFriendActivityAt: null },
        }))
        await options.deliverySink.onDelivery({ kind: "settle", text: "A useful answer." })
        return { response: "A useful answer.", ponderDeferred: false, deliveries: [], deliveryFailures: [], sessionPath, causalSessionEventIds: ["evt-000001"] }
      }),
    })

    await f.getOnMessage()({ updateId: 93, messageId: "94", userId: "42", chatId: "42", text: "help" })

    const envelope = JSON.parse(fs.readFileSync(sessionPath, "utf8"))
    expect(envelope.events).toEqual([expect.objectContaining({
      role: "assistant",
      content: "A useful answer.",
      relations: expect.objectContaining({ references: expect.arrayContaining([expect.stringMatching(/^telegram-artifact:/), "telegram-message:71"]) }),
    })])
    const artifactName = fs.readdirSync(path.join(f.agentRoot, "state", "telegram", "effects"))[0]!
    expect(JSON.parse(fs.readFileSync(path.join(f.agentRoot, "state", "telegram", "effects", artifactName), "utf8")).parts[0]).toMatchObject({ state: "session_recorded", sessionEventId: "evt-000001" })
  })

  it("binds transcript-readback delivery and replies to its persisted canonical assistant event", async () => {
    let sessionPath = ""
    const f = fixture({
      runTurn: vi.fn(async (options: any) => {
        sessionPath = getSenseSessionPath("slugger", options.friendId, "telegram", options.sessionKey, f.agentRoot)
        fs.mkdirSync(path.dirname(sessionPath), { recursive: true })
        const firstTurn = !fs.existsSync(sessionPath)
        if (firstTurn) fs.writeFileSync(sessionPath, JSON.stringify({
          version: 2,
          events: [{
            id: "evt-000001", sequence: 1, role: "assistant", content: "Recovered canonical answer.", name: null, toolCallId: null, toolCalls: [], attachments: [],
            time: { authoredAt: null, authoredAtSource: "local", observedAt: null, observedAtSource: "local", recordedAt: "2026-08-29T17:00:00.000Z", recordedAtSource: "save" },
            relations: { replyToEventId: null, threadRootEventId: null, references: [], toolCallId: null, supersedesEventId: null, redactsEventId: null },
            provenance: { captureKind: "live", legacyVersion: null, sourceMessageIndex: null },
          }],
          projection: { eventIds: ["evt-000001"], trimmed: false, maxTokens: null, contextMargin: null, inputTokens: null, projectedAt: null },
          lastUsage: null,
          state: { mustResolveBeforeHandoff: false, lastFriendActivityAt: null },
        }))
        return { response: "Recovered canonical answer.", ponderDeferred: false, deliveries: [], deliveryFailures: [], sessionPath, ...(firstTurn ? { responseCausalSessionEventId: "evt-000001" } : {}) }
      }),
    })

    await f.getOnMessage()({ updateId: 915, messageId: "916", userId: "42", chatId: "42", text: "recover it" })

    expect(sent(f.api.request)).toHaveLength(1)
    const envelope = JSON.parse(fs.readFileSync(sessionPath, "utf8"))
    expect(envelope.events).toHaveLength(1)
    expect(envelope.events[0]).toMatchObject({ id: "evt-000001", role: "assistant", content: "Recovered canonical answer." })
    expect(envelope.events[0].relations.references).toEqual(expect.arrayContaining([expect.stringMatching(/^telegram-artifact:/u), "telegram-message:71"]))
    const artifactRoot = path.join(f.agentRoot, "state", "telegram", "effects")
    const artifact = JSON.parse(fs.readFileSync(path.join(artifactRoot, fs.readdirSync(artifactRoot)[0]!), "utf8"))
    expect(artifact.parts[0]).toMatchObject({ state: "session_recorded", messageId: 71, sessionEventId: "evt-000001" })

    await f.getOnMessage()({ updateId: 917, messageId: "918", userId: "42", chatId: "42", text: "what did you mean?", replyToMessageId: "71" })
    expect(f.runTurn.mock.calls[1]![0].ingressRelations.replyToEventId).toBe("evt-000001")
  })

  it("repairs the exact inbound before accepted output when an existing-session turn fails", async () => {
    let sessionPath = ""
    const f = fixture({
      runTurn: vi.fn(async (options: any) => {
        sessionPath = getSenseSessionPath("slugger", options.friendId, "telegram", options.sessionKey, f.agentRoot)
        fs.mkdirSync(path.dirname(sessionPath), { recursive: true })
        fs.writeFileSync(sessionPath, JSON.stringify({
          version: 2,
          events: [{ id: "evt-000001", sequence: 1, role: "user", content: "older", name: null, toolCallId: null, toolCalls: [], attachments: [], time: { authoredAt: null, authoredAtSource: "unknown", observedAt: null, observedAtSource: "ingest", recordedAt: "2026-08-29T17:00:00.000Z", recordedAtSource: "save" }, relations: { replyToEventId: null, threadRootEventId: null, references: [], toolCallId: null, supersedesEventId: null, redactsEventId: null }, provenance: { captureKind: "live", legacyVersion: null, sourceMessageIndex: null } }],
          projection: { eventIds: ["evt-000001"], trimmed: false, maxTokens: null, contextMargin: null, inputTokens: null, projectedAt: null },
          lastUsage: null,
          state: { mustResolveBeforeHandoff: false, lastFriendActivityAt: null },
        }))
        await options.deliverySink.onDelivery({ kind: "speak", text: "I started checking." })
        throw new Error("provider failed after speak")
      }),
    })

    await f.getOnMessage()({ updateId: 930, messageId: "931", userId: "42", chatId: "42", text: "Please check it" })

    const events = JSON.parse(fs.readFileSync(sessionPath, "utf8")).events
    expect(events.map((event: any) => [event.role, event.content])).toEqual([
      ["user", "older"],
      ["user", "Please check it"],
      ["assistant", "I started checking."],
    ])
    expect(events[1].relations.references).toContain(inboundReference(930, "931"))
  })

  it("binds a Telegram reply to the exact recorded artifact and request", async () => {
    const f = fixture()
    await f.getOnMessage()({ updateId: 95, messageId: "96", userId: "42", chatId: "42", text: "first" })
    const journalRoot = path.join(f.agentRoot, "state", "telegram", "effects")
    const artifactPath = path.join(journalRoot, fs.readdirSync(journalRoot)[0]!)
    const artifact = JSON.parse(fs.readFileSync(artifactPath, "utf8"))
    artifact.target.requestId = "req-7"
    artifact.parts[0].state = "accepted"
    delete artifact.parts[0].sessionEventId
    fs.writeFileSync(artifactPath, JSON.stringify(artifact))
    const firstTurn = f.runTurn.mock.calls[0]![0]
    const replySessionPath = getSenseSessionPath("slugger", firstTurn.friendId, "telegram", firstTurn.sessionKey, f.agentRoot)
    fs.mkdirSync(path.dirname(replySessionPath), { recursive: true })
    fs.writeFileSync(replySessionPath, JSON.stringify({
      version: 2,
      events: [{ id: "evt-000007", sequence: 7, role: "assistant", content: "All systems nominal.", name: "telegram-butler", toolCallId: null, toolCalls: [], attachments: [], time: { authoredAt: null, authoredAtSource: "local", observedAt: null, observedAtSource: "local", recordedAt: "2026-08-29T18:00:00.000Z", recordedAtSource: "save" }, relations: { replyToEventId: null, threadRootEventId: null, references: [`telegram-artifact:${artifact.id}`, "telegram-message:71"], toolCallId: null, supersedesEventId: null, redactsEventId: null }, provenance: { captureKind: "synthetic", legacyVersion: null, sourceMessageIndex: null } }],
      projection: { eventIds: ["evt-000007"], trimmed: false, maxTokens: null, contextMargin: null, inputTokens: null, projectedAt: null },
      lastUsage: null,
      state: { mustResolveBeforeHandoff: false, lastFriendActivityAt: null },
    }))

    await f.getOnMessage()({ updateId: 97, messageId: "98", userId: "42", chatId: "42", text: "that one", replyToMessageId: "71" })

    expect(f.runTurn).toHaveBeenLastCalledWith(expect.objectContaining({
      ingressRelations: {
        replyToEventId: "evt-000007",
        threadRootEventId: null,
        references: [inboundReference(97, "98"), `telegram-artifact:${artifact.id}`, "request:req-7"],
      },
    }))

    await f.getOnMessage()({ updateId: 99, messageId: "100", userId: "42", chatId: "42", text: "unknown reply", replyToMessageId: "999" })
    expect(f.runTurn).toHaveBeenLastCalledWith(expect.objectContaining({ ingressRelations: expect.objectContaining({ replyToEventId: null }) }))

    expect(f.runTurn.mock.lastCall![0]).not.toHaveProperty("replyingTo")

    // A reply to a message the journal never mapped (a notice, older history) still carries Telegram's quote (2026-10-29).
    await f.getOnMessage()({ updateId: 101, messageId: "102", userId: "42", chatId: "42", text: "keep waiting", replyToMessageId: "998", replyToText: "three episodes are stuck", replyToAuthor: "agent" })
    expect(f.runTurn).toHaveBeenLastCalledWith(expect.objectContaining({
      ingressRelations: expect.objectContaining({ replyToEventId: null }),
      replyingTo: { text: "three episodes are stuck", author: "agent" },
    }))
    await f.getOnMessage()({ updateId: 103, messageId: "104", userId: "42", chatId: "42", text: "and this", replyToMessageId: "997", replyToText: "my note" })
    expect(f.runTurn).toHaveBeenLastCalledWith(expect.objectContaining({ replyingTo: { text: "my note" } }))
  })

  it("persists one HMAC-bound acceptance receipt with observed provider, tool, and delivery counts", async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "telegram-acceptance-receipt-"))
    const runTurn = vi.fn(async (options: any) => {
      await options.deliverySink.onDelivery({ kind: "settle", text: "The model's unconstrained prose must not become the live fact claim." })
      return { response: "The model's unconstrained prose must not become the live fact claim.", ponderDeferred: false, deliveries: [{ kind: "settle", text: "The model's unconstrained prose must not become the live fact claim." }], deliveryFailures: [], providerInvocationCount: 2, toolInvocationCount: 1 }
    })
    const grounding = { serverName: "Sanctuary", unraidVersion: "7.2.3", apiVersion: "4.37.1", arrayState: "STARTED", degraded: false }
    const groundingHash = createHash("sha256").update(JSON.stringify(grounding)).digest("hex")
    const runWithToolReceiptCollection = async (operation: () => Promise<unknown>, observer: { toolResultDigests: string[]; toolGroundings?: unknown[] }) => {
      observer.toolResultDigests.push(HEX_DIGEST)
      observer.toolGroundings?.push({ toolName: "unraid_get_system", resultDigest: HEX_DIGEST, groundingDigest: groundingHash, sourceIdentityDigest: "9".repeat(64), observedAt: "2026-08-20T16:00:00.000Z", facts: grounding })
      return { result: await operation(), toolResultDigests: [...observer.toolResultDigests], toolGroundings: [...(observer.toolGroundings ?? [])] }
    }
    const f = fixture({ agentName: "sanctuary", acceptanceMarker: () => ({ scenarioHandleDigest: "a".repeat(64), label: "unit-16d-whats-up" }), acceptanceReceiptRoot: root, runTurn, runWithToolReceiptCollection })

    await f.getOnMessage()({ updateId: 9, messageId: "10", userId: "42", chatId: "42", text: "status" })

    const receipt = JSON.parse(fs.readFileSync(path.join(root, "state", "acceptance", "telegram-turns.ndjson"), "utf8"))
    const v4Digest = (purpose: string, value: string) => telegramEvidenceDigest(RECEIPT_KEY, "v4", purpose, value)
    const canonicalText = "Sanctuary is running Unraid 7.2.3 with the array STARTED and not degraded."
    const deliveries = [{ messageIdDigest: v4Digest("delivery", "71"), chunkDigest: v4Digest("chunk", canonicalText), redactedText: canonicalText, utf16Units: canonicalText.length }]
    expect(receipt).toMatchObject({ schemaVersion: "sanctuary-telegram-turn-receipt-v4", scenarioHandleDigest: "a".repeat(64), status: "success", errorCategory: null, providerInvocationCount: 2, toolInvocationCount: 1, deliveryCount: 1, updateDigest: v4Digest("update", ["9", "10"].join("\0")), sequenceDigest: v4Digest("sequence", "9"), responseDigest: v4Digest("response", JSON.stringify(deliveries)), deliveries, toolGroundings: [{ toolName: "unraid_get_system", resultDigest: HEX_DIGEST, groundingDigest: groundingHash, sourceIdentityDigest: "9".repeat(64), observedAt: "2026-08-20T16:00:00.000Z", facts: grounding }], receiptMac: expect.stringMatching(/^[0-9a-f]{64}$/u) })
    expect(receipt.receiptMac).toBe(butlerTelegramReceiptMac(RECEIPT_KEY, receipt))
    expect(f.api.request).toHaveBeenCalledWith("sendMessage", { chat_id: "42", text: canonicalText, parse_mode: "HTML" }, undefined)
    expect(JSON.stringify(receipt)).not.toContain('"updateId":9')
    expect(JSON.stringify(receipt)).not.toContain('"messageId":"10"')
  })

  it("normalizes only canonical grounded query intents and fails closed on multiple model deliveries", async () => {
    const grounding = { serverName: "Sanctuary", unraidVersion: "7.2.3", apiVersion: "4.37.1", arrayState: "STARTED", degraded: false }
    const groundingHash = createHash("sha256").update(JSON.stringify(grounding)).digest("hex")
    const collect = async (operation: () => Promise<unknown>, observer: { toolResultDigests: string[]; toolGroundings?: unknown[] }) => {
      observer.toolResultDigests.push(HEX_DIGEST)
      observer.toolGroundings?.push({ toolName: "unraid_get_system", resultDigest: HEX_DIGEST, groundingDigest: groundingHash, sourceIdentityDigest: "9".repeat(64), observedAt: "2026-08-20T16:00:00.000Z", facts: grounding })
      return { result: await operation(), toolResultDigests: [...observer.toolResultDigests], toolGroundings: [...(observer.toolGroundings ?? [])] }
    }
    const ordinary = fixture({ agentName: "sanctuary",
      runWithToolReceiptCollection: collect,
      runTurn: async (options: any) => {
        await options.deliverySink.onDelivery({ kind: "settle", text: "Ordinary grounded prose remains under agent control." })
        return { response: "Ordinary grounded prose remains under agent control.", ponderDeferred: false, deliveries: [], deliveryFailures: [] }
      },
    })
    await ordinary.getOnMessage()({ updateId: 20, messageId: "21", userId: "42", chatId: "42", text: "Explain the server architecture" })
    expect(ordinary.api.request).toHaveBeenCalledWith("sendMessage", { chat_id: "42", text: "Ordinary grounded prose remains under agent control.", parse_mode: "HTML" }, undefined)

    const duplicateRoot = fs.mkdtempSync(path.join(os.tmpdir(), "telegram-grounded-duplicate-"))
    const duplicate = fixture({ agentName: "sanctuary",
      acceptanceMarker: () => ({ scenarioHandleDigest: "d".repeat(64), label: "unit-16d-whats-up" }),
      acceptanceReceiptRoot: duplicateRoot,
      runWithToolReceiptCollection: collect,
      runTurn: async (options: any) => {
        await options.deliverySink.onDelivery({ kind: "settle", text: "first" })
        await options.deliverySink.onDelivery({ kind: "settle", text: "second" })
        return { response: "second", ponderDeferred: false, deliveries: [], deliveryFailures: [] }
      },
    })
    await duplicate.getOnMessage()({ updateId: 22, messageId: "23", userId: "42", chatId: "42", text: "what's up?" })
    expect(sent(duplicate.api.request)).toHaveLength(1)
    expect(duplicate.api.request).toHaveBeenCalledWith("sendMessage", { chat_id: "42", text: "I couldn't complete that turn. The failure was recorded; please try again.", parse_mode: "HTML" }, undefined)
    expect(JSON.parse(fs.readFileSync(receiptPath(duplicateRoot), "utf8"))).toMatchObject({ status: "error", deliveryCount: 1 })
    fs.rmSync(duplicateRoot, { recursive: true, force: true })
  })

  it("grounds the canonical storage intent and contains a missing grounding", async () => {
    const storage = { array: { state: "STARTED", degraded: false, usedBytes: 8_000_000_000_000, freeBytes: 2_000_000_000_000, usedPercent: 80 }, shares: [], truncated: false }
    const sessionPath = path.join(fs.mkdtempSync(path.join(os.tmpdir(), "telegram-storage-grounding-")), "session.json")
    const collect = async (operation: () => Promise<unknown>, observer: { toolResultDigests: string[]; toolGroundings?: unknown[] }) => {
      observer.toolGroundings?.push({ toolName: "unraid_get_storage", resultDigest: HEX_DIGEST, groundingDigest: createHash("sha256").update(JSON.stringify(storage)).digest("hex"), sourceIdentityDigest: "9".repeat(64), observedAt: "2026-08-20T16:00:00.000Z", facts: storage })
      return { result: await operation(), toolResultDigests: [], toolGroundings: [...(observer.toolGroundings ?? [])] }
    }
    const grounded = fixture({ agentName: "sanctuary",
      acceptanceMarker: () => ({ scenarioHandleDigest: HEX_DIGEST, label: "unit-16d-1-space" }),
      acceptanceReceiptRoot: path.dirname(sessionPath),
      runWithToolReceiptCollection: collect,
      runTurn: vi.fn(async () => ({ response: "ignored", sessionPath, deliveries: [], deliveryFailures: [], ponderDeferred: false })),
    })
    await grounded.getOnMessage()({ updateId: 24, messageId: "25", userId: "42", chatId: "42", text: "how much space is left?" })
    expect(grounded.api.request).toHaveBeenCalledWith("sendMessage", { chat_id: "42", text: "There is 2 TB free and the array is 80% used.", parse_mode: "HTML" }, undefined)

    const missing = fixture({ agentName: "sanctuary",
      acceptanceMarker: () => ({ scenarioHandleDigest: "e".repeat(64), label: "unit-16d-whats-up" }),
      acceptanceReceiptRoot: fs.mkdtempSync(path.join(os.tmpdir(), "telegram-missing-grounding-")),
      runWithToolReceiptCollection: async (operation) => ({ result: await operation(), toolResultDigests: [], toolGroundings: [] }),
      runTurn: vi.fn(async () => ({ response: "ungrounded", deliveries: [], deliveryFailures: [], ponderDeferred: false })),
    })
    await missing.getOnMessage()({ updateId: 26, messageId: "27", userId: "42", chatId: "42", text: "status" })
    expect(missing.api.request).toHaveBeenCalledWith("sendMessage", { chat_id: "42", text: "I couldn't complete that turn. The failure was recorded; please try again.", parse_mode: "HTML" }, undefined)
  })

  it("records partial chunk delivery as an error without sending a duplicate fallback", async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "telegram-partial-receipt-"))
    const api = deliveryApi({ message_id: 71 }, new Error("second chunk failed"))
    const long = "x".repeat(7_000)
    const runTurn = vi.fn(async (options: any) => {
      options.turnMetricsObserver.providerInvocationCount += 1
      options.turnMetricsObserver.toolInvocationCount += 1
      await options.deliverySink.onDelivery({ kind: "settle", text: long })
      return { response: long, ponderDeferred: false, deliveries: [], deliveryFailures: [], providerInvocationCount: 1, toolInvocationCount: 0 }
    })
    const f = fixture({ api, runTurn, acceptanceMarker: () => ({ scenarioHandleDigest: "b".repeat(64) }), acceptanceReceiptRoot: root })

    await f.getOnMessage()({ updateId: 11, messageId: "12", userId: "42", chatId: "42", text: "long" })

    expect(sent(api.request)).toHaveLength(2)
    const receipt = JSON.parse(fs.readFileSync(path.join(root, "state", "acceptance", "telegram-turns.ndjson"), "utf8"))
    expect(receipt).toMatchObject({ status: "error", errorCategory: "Error", deliveryCount: 1, providerInvocationCount: 1, toolInvocationCount: 1 })
    expect(receipt.deliveries).toHaveLength(1)
  })

  it("does not turn an acceptance receipt write failure into another Telegram reply", async () => {
    const rootFile = path.join(fs.mkdtempSync(path.join(os.tmpdir(), "telegram-receipt-failure-")), "not-a-directory")
    fs.writeFileSync(rootFile, "blocked")
    const f = fixture({ acceptanceMarker: () => ({ scenarioHandleDigest: "c".repeat(64) }), acceptanceReceiptRoot: rootFile })
    await f.getOnMessage()({ updateId: 13, messageId: "14", userId: "42", chatId: "42", text: "status" })
    expect(sent(f.api.request)).toHaveLength(1)
  })

  it.each([
    ["invalid JSON", "{"],
    ["primitive row", "null"],
    ["extra field", JSON.stringify(validTurnReceipt({ extra: true }))],
    ["array scenario digest", JSON.stringify(validTurnReceipt({ scenarioHandleDigest: [HEX_DIGEST] }))],
    ["array status", JSON.stringify(validTurnReceipt({ status: ["success"] }))],
    ["success with an error category", JSON.stringify(validTurnReceipt({ errorCategory: "Error" }))],
    ["error without an error category", JSON.stringify(validTurnReceipt({ status: "error" }))],
    ["empty error category", JSON.stringify(validTurnReceipt({ status: "error", errorCategory: "" }))],
    ["untyped digest", JSON.stringify(validTurnReceipt({ updateDigest: ["1".repeat(64)] }))],
    ["too many tool result digests", JSON.stringify(validTurnReceipt({ toolResultDigests: Array(101).fill(HEX_DIGEST) }))],
    ["untyped tool result digest", JSON.stringify(validTurnReceipt({ toolResultDigests: [[HEX_DIGEST]] }))],
    ["delivery with extra field", JSON.stringify(validTurnReceipt({ deliveryCount: 1, deliveries: [{ messageIdDigest: HEX_DIGEST, chunkDigest: HEX_DIGEST, extra: true }] }))],
    ["too many deliveries", JSON.stringify(validTurnReceipt({ deliveryCount: 101, deliveries: Array.from({ length: 101 }, () => ({ messageIdDigest: HEX_DIGEST, chunkDigest: HEX_DIGEST })) }))],
    ["delivery count mismatch", JSON.stringify(validTurnReceipt({ deliveryCount: 1 }))],
    ["fractional provider count", JSON.stringify(validTurnReceipt({ providerInvocationCount: 1.5 }))],
    ["excessive tool count", JSON.stringify(validTurnReceipt({ toolInvocationCount: 1_001 }))],
    ["noncanonical timestamp", JSON.stringify(validTurnReceipt({ completedAt: "2026-08-20" }))],
    ["oversized row", JSON.stringify(validTurnReceipt({ extra: "x".repeat(17 * 1024) }))],
  ])("refuses to append after a corrupt existing ledger row: %s", async (_label, corruptRow) => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "telegram-corrupt-ledger-"))
    writeLedger(root, [corruptRow])
    const before = fs.readFileSync(receiptPath(root), "utf8")
    const f = fixture({ acceptanceMarker: () => ({ scenarioHandleDigest: HEX_DIGEST }), acceptanceReceiptRoot: root })

    await f.getOnMessage()({ updateId: 20, messageId: "21", userId: "42", chatId: "42", text: "status" })

    expect(fs.readFileSync(receiptPath(root), "utf8")).toBe(before)
    expect(sent(f.api.request)).toHaveLength(1)
  })

  it("validates a newly generated receipt before creating the ledger", async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "telegram-invalid-incoming-receipt-"))
    const f = fixture({
      acceptanceMarker: (() => ({ scenarioHandleDigest: [HEX_DIGEST] })) as any,
      acceptanceReceiptRoot: root,
    })

    await f.getOnMessage()({ updateId: 21, messageId: "22", userId: "42", chatId: "42", text: "status" })

    expect(fs.existsSync(receiptPath(root))).toBe(false)
    expect(sent(f.api.request)).toHaveLength(1)
  })

  it("rejects ledgers above both the row-count and aggregate-byte read bounds", async () => {
    const tooManyRoot = fs.mkdtempSync(path.join(os.tmpdir(), "telegram-too-many-rows-"))
    writeLedger(tooManyRoot, Array.from({ length: 501 }, () => JSON.stringify(validTurnReceipt())))
    const tooMany = fixture({ acceptanceMarker: () => ({ scenarioHandleDigest: HEX_DIGEST }), acceptanceReceiptRoot: tooManyRoot })
    await tooMany.getOnMessage()({ updateId: 22, messageId: "23", userId: "42", chatId: "42", text: "status" })
    expect(fs.readFileSync(receiptPath(tooManyRoot), "utf8").trim().split("\n")).toHaveLength(501)

    const oversizedRoot = fs.mkdtempSync(path.join(os.tmpdir(), "telegram-oversized-ledger-"))
    fs.mkdirSync(path.dirname(receiptPath(oversizedRoot)), { recursive: true })
    fs.writeFileSync(receiptPath(oversizedRoot), "x".repeat(4 * 1024 * 1024 + 1), "utf8")
    const afterPreReadStat = vi.fn()
    const oversized = fixture({ acceptanceMarker: () => ({ scenarioHandleDigest: HEX_DIGEST }), acceptanceReceiptRoot: oversizedRoot, afterAcceptanceLedgerPreReadStat: afterPreReadStat })
    await oversized.getOnMessage()({ updateId: 24, messageId: "25", userId: "42", chatId: "42", text: "status" })
    expect(fs.statSync(receiptPath(oversizedRoot)).size).toBe(4 * 1024 * 1024 + 1)
    expect(afterPreReadStat).not.toHaveBeenCalled()
  })

  it.each(["symbolic link", "directory"])("refuses a non-regular existing ledger: %s", async (kind) => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "telegram-nonregular-ledger-"))
    fs.mkdirSync(path.dirname(receiptPath(root)), { recursive: true })
    const target = path.join(root, "target.ndjson")
    const original = `${JSON.stringify(validTurnReceipt())}\n`
    if (kind === "symbolic link") {
      fs.writeFileSync(target, original, "utf8")
      fs.symlinkSync(target, receiptPath(root))
    } else {
      fs.mkdirSync(receiptPath(root))
    }
    const f = fixture({ acceptanceMarker: () => ({ scenarioHandleDigest: HEX_DIGEST }), acceptanceReceiptRoot: root })

    await f.getOnMessage()({ updateId: 25, messageId: "26", userId: "42", chatId: "42", text: "status" })

    if (kind === "symbolic link") {
      expect(fs.lstatSync(receiptPath(root)).isSymbolicLink()).toBe(true)
      expect(fs.readFileSync(target, "utf8")).toBe(original)
    } else {
      expect(fs.statSync(receiptPath(root)).isDirectory()).toBe(true)
    }
  })

  it("refuses to append when a regular ledger changes during its bounded read", async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "telegram-changing-ledger-"))
    const original = JSON.stringify(validTurnReceipt({ scenarioHandleDigest: "b".repeat(64) }))
    const replacement = JSON.stringify(validTurnReceipt({ scenarioHandleDigest: "c".repeat(64) }))
    expect(replacement).toHaveLength(original.length)
    writeLedger(root, [original])
    const f = fixture({
      acceptanceMarker: () => ({ scenarioHandleDigest: HEX_DIGEST }),
      acceptanceReceiptRoot: root,
      afterAcceptanceLedgerPreReadStat: (filePath) => fs.writeFileSync(filePath, `${replacement}\n`, "utf8"),
    })

    await f.getOnMessage()({ updateId: 27, messageId: "28", userId: "42", chatId: "42", text: "status" })

    expect(fs.readFileSync(receiptPath(root), "utf8")).toBe(`${replacement}\n`)
  })

  it("refuses to append when a regular ledger is truncated during its bounded read", async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "telegram-truncated-ledger-"))
    writeLedger(root, [JSON.stringify(validTurnReceipt())])
    const f = fixture({
      acceptanceMarker: () => ({ scenarioHandleDigest: HEX_DIGEST }),
      acceptanceReceiptRoot: root,
      afterAcceptanceLedgerPreReadStat: (filePath) => fs.truncateSync(filePath, 0),
    })

    await f.getOnMessage()({ updateId: 28, messageId: "29", userId: "42", chatId: "42", text: "status" })

    expect(fs.readFileSync(receiptPath(root), "utf8")).toBe("")
  })

  it("rejects a newly generated schema-valid receipt above the row-byte bound", async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "telegram-oversized-incoming-receipt-"))
    // A hundred paragraphs, each too long to share a message: a hundred messages.
    const text = Array.from({ length: 100 }, () => "x".repeat(1_300)).join("\n\n")
    expect(splitTelegramMarkdown(text)).toHaveLength(100)
    let messageId = 100
    const api: TelegramBotApi = { request: vi.fn(async () => ({ message_id: ++messageId })), stop: vi.fn() }
    const runTurn = vi.fn(async (options: any) => {
      await options.deliverySink.onDelivery({ kind: "settle", text })
      return { response: text, ponderDeferred: false, deliveries: [{ kind: "settle", text }], deliveryFailures: [], providerInvocationCount: 1, toolInvocationCount: 100 }
    })
    const runWithToolReceiptCollection = async (operation: () => Promise<unknown>, observer: { toolResultDigests: string[] }) => {
      observer.toolResultDigests.push(...Array(100).fill(HEX_DIGEST))
      return { result: await operation(), toolResultDigests: [...observer.toolResultDigests] }
    }
    const f = fixture({ api, runTurn, runWithToolReceiptCollection, acceptanceMarker: () => ({ scenarioHandleDigest: HEX_DIGEST }), acceptanceReceiptRoot: root })

    await f.getOnMessage()({ updateId: 30, messageId: "31", userId: "42", chatId: "42", text: "large" })

    expect(sent(api.request)).toHaveLength(100)
    expect(fs.existsSync(receiptPath(root))).toBe(false)
  })

  it("retains exactly the newest 500 valid receipts", async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "telegram-500-ledger-"))
    const oldestDigest = "b".repeat(64)
    const rows = [JSON.stringify(validTurnReceipt({ scenarioHandleDigest: oldestDigest }))]
    rows.push(...Array.from({ length: 499 }, () => JSON.stringify(validTurnReceipt())))
    writeLedger(root, rows)
    const f = fixture({ acceptanceMarker: () => ({ scenarioHandleDigest: "c".repeat(64) }), acceptanceReceiptRoot: root })

    await f.getOnMessage()({ updateId: 26, messageId: "27", userId: "42", chatId: "42", text: "status" })

    const ledger = readLedger(root)
    expect(ledger).toHaveLength(500)
    expect(ledger.some((row) => row.scenarioHandleDigest === oldestDigest)).toBe(false)
    expect(ledger.at(-1)?.scenarioHandleDigest).toBe("c".repeat(64))
  })

  it("trims oldest receipts until the final aggregate remains within four MiB", async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "telegram-byte-bound-ledger-"))
    const delivery = { messageIdDigest: HEX_DIGEST, chunkDigest: HEX_DIGEST }
    const largeRow = (deliveryCount: number) => JSON.stringify(validTurnReceipt({
      toolResultDigests: Array(100).fill(HEX_DIGEST),
      deliveryCount,
      deliveries: Array.from({ length: deliveryCount }, () => delivery),
    }))
    const rows = [JSON.stringify(validTurnReceipt({ scenarioHandleDigest: "b".repeat(64) }))]
    rows.push(...Array.from({ length: 336 }, () => largeRow(7)))
    rows.push(...Array.from({ length: 163 }, () => largeRow(6)))
    writeLedger(root, rows)
    expect(fs.statSync(receiptPath(root)).size).toBeLessThanOrEqual(4 * 1024 * 1024)
    const f = fixture({ acceptanceMarker: () => ({ scenarioHandleDigest: "c".repeat(64) }), acceptanceReceiptRoot: root })

    await f.getOnMessage()({ updateId: 28, messageId: "29", userId: "42", chatId: "42", text: "status" })

    expect(fs.statSync(receiptPath(root)).size).toBeLessThanOrEqual(4 * 1024 * 1024)
    expect(readLedger(root)).toHaveLength(499)
  })

  it("serializes concurrent receipt appends without losing either turn", async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "telegram-concurrent-ledger-"))
    let messageId = 70
    const api: TelegramBotApi = { request: vi.fn(async () => ({ message_id: ++messageId })), stop: vi.fn() }
    const f = fixture({ api, acceptanceMarker: () => ({ scenarioHandleDigest: HEX_DIGEST }), acceptanceReceiptRoot: root })

    await Promise.all([
      f.getOnMessage()({ updateId: 30, messageId: "31", userId: "42", chatId: "42", text: "first" }),
      f.getOnMessage()({ updateId: 32, messageId: "33", userId: "42", chatId: "42", text: "second" }),
    ])

    const ledger = readLedger(root)
    expect(ledger).toHaveLength(2)
    expect(new Set(ledger.map((row) => row.updateDigest))).toEqual(new Set([
      receiptDigest("update", ["30", "31"].join("\0")),
      receiptDigest("update", ["32", "33"].join("\0")),
    ]))
  })

  it("recovers the append queue after a prior persistence failure", async () => {
    const root = path.join(fs.mkdtempSync(path.join(os.tmpdir(), "telegram-ledger-recovery-")), "blocked")
    fs.writeFileSync(root, "not a directory")
    const f = fixture({ acceptanceMarker: () => ({ scenarioHandleDigest: HEX_DIGEST }), acceptanceReceiptRoot: root })
    await f.getOnMessage()({ updateId: 34, messageId: "35", userId: "42", chatId: "42", text: "first" })
    fs.unlinkSync(root)
    fs.mkdirSync(root)

    await f.getOnMessage()({ updateId: 36, messageId: "37", userId: "42", chatId: "42", text: "second" })

    expect(readLedger(root)).toHaveLength(1)
    expect(readLedger(root)[0]?.updateDigest).toBe(receiptDigest("update", ["36", "37"].join("\0")))
  })

  it("lets a concurrently queued receipt proceed through a rejected predecessor", async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "telegram-ledger-concurrent-failure-"))
    const f = fixture({
      acceptanceMarker: () => ({ scenarioHandleDigest: HEX_DIGEST }), acceptanceReceiptRoot: root,
      afterAcceptanceLedgerPreReadStat: () => { throw new Error("synthetic receipt read failure") },
    })
    writeLedger(root, [JSON.stringify(validTurnReceipt())])
    await Promise.all([
      f.getOnMessage()({ updateId: 40, messageId: "41", userId: "42", chatId: "42", text: "first" }),
      f.getOnMessage()({ updateId: 42, messageId: "43", userId: "42", chatId: "42", text: "second" }),
    ])
    expect(readLedger(root)).toHaveLength(1)
  })

  it("records message identifiers when a response-only turn uses fallback delivery", async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "telegram-response-only-"))
    const f = fixture({
      acceptanceMarker: () => ({ scenarioHandleDigest: HEX_DIGEST }), acceptanceReceiptRoot: root,
      runTurn: vi.fn(async () => ({ response: "response only", deliveries: [], deliveryFailures: [], ponderDeferred: false })),
    })
    await f.getOnMessage()({ updateId: 44, messageId: "45", userId: "42", chatId: "42", text: "hello" })
    expect(readLedger(root)[0]).toMatchObject({ deliveryCount: 1, deliveries: [{ messageIdDigest: expect.any(String), chunkDigest: expect.any(String) }] })
  })

  it("classifies storage wording and records a non-Error receipt persistence failure", async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "telegram-storage-nonerror-"))
    writeLedger(root, [JSON.stringify(validTurnReceipt())])
    const f = fixture({
      acceptanceMarker: () => ({ scenarioHandleDigest: HEX_DIGEST }), acceptanceReceiptRoot: root,
      afterAcceptanceLedgerPreReadStat: () => { throw "non-error" },
    })
    await f.getOnMessage()({ updateId: 46, messageId: "47", userId: "42", chatId: "42", text: "how much storage is left?" })
    expect(readLedger(root)).toHaveLength(1)
  })

  it("binds each successful Telegram chunk to its ordered message id", async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "telegram-ordered-chunks-"))
    const text = "x".repeat(7_000)
    const chunks = splitTelegramMarkdown(text)
    expect(chunks).toHaveLength(2)
    const api = deliveryApi({ message_id: 71 }, { message_id: 72 })
    const runTurn = vi.fn(async (options: any) => {
      await options.deliverySink.onDelivery({ kind: "settle", text })
      return { response: text, ponderDeferred: false, deliveries: [{ kind: "settle", text }], deliveryFailures: [], providerInvocationCount: 1, toolInvocationCount: 0 }
    })
    const f = fixture({ api, runTurn, acceptanceMarker: () => ({ scenarioHandleDigest: HEX_DIGEST }), acceptanceReceiptRoot: root })

    await f.getOnMessage()({ updateId: 38, messageId: "39", userId: "42", chatId: "42", text: "long" })

    const receipt = readLedger(root)[0]!
    const deliveries = [
      { messageIdDigest: receiptDigest("delivery", "71"), chunkDigest: receiptDigest("chunk", chunks[0]!) },
      { messageIdDigest: receiptDigest("delivery", "72"), chunkDigest: receiptDigest("chunk", chunks[1]!) },
    ]
    expect(receipt.deliveries).toEqual(deliveries)
    expect(receipt.responseDigest).toBe(receiptDigest("response", JSON.stringify(deliveries)))
  })

  it("records the fallback delivery when the turn fails before sending", async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "telegram-fallback-success-"))
    const runTurn = vi.fn(async (options: any) => {
      options.turnMetricsObserver.providerInvocationCount += 1
      throw new TypeError("turn failed")
    })
    const f = fixture({ runTurn, acceptanceMarker: () => ({ scenarioHandleDigest: HEX_DIGEST }), acceptanceReceiptRoot: root })

    await f.getOnMessage()({ updateId: 40, messageId: "41", userId: "42", chatId: "42", text: "fail" })

    expect(readLedger(root)[0]).toMatchObject({ status: "error", errorCategory: "TypeError", providerInvocationCount: 1, deliveryCount: 1 })
  })

  it("retains tool-result digests and invocation counters in a rejected Telegram turn", async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "telegram-rejected-evidence-"))
    const toolDigest = "d".repeat(64)
    const runTurn = vi.fn(async (options: any) => {
      options.turnMetricsObserver.providerInvocationCount += 1
      options.turnMetricsObserver.toolInvocationCount += 2
      throw new Error("turn failed after tool result")
    })
    const runWithToolReceiptCollection = async (operation: () => Promise<unknown>, observer: { toolResultDigests: string[] }) => {
      observer.toolResultDigests.push(toolDigest)
      return { result: await operation(), toolResultDigests: [...observer.toolResultDigests] }
    }
    const f = fixture({ runTurn, runWithToolReceiptCollection, acceptanceMarker: () => ({ scenarioHandleDigest: HEX_DIGEST }), acceptanceReceiptRoot: root })

    await f.getOnMessage()({ updateId: 41, messageId: "42", userId: "42", chatId: "42", text: "fail" })

    expect(readLedger(root)[0]).toMatchObject({
      status: "error",
      providerInvocationCount: 1,
      toolInvocationCount: 2,
      toolResultDigests: [toolDigest],
    })
  })

  it("records zero deliveries and still persists evidence when the fallback send fails", async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "telegram-fallback-failure-"))
    const api: TelegramBotApi = { request: vi.fn().mockRejectedValue(new Error("Telegram unavailable")), stop: vi.fn() }
    const runTurn = vi.fn(async (options: any) => {
      options.turnMetricsObserver.providerInvocationCount += 1
      options.turnMetricsObserver.toolInvocationCount += 1
      throw new Error("turn failed")
    })
    const f = fixture({ api, runTurn, acceptanceMarker: () => ({ scenarioHandleDigest: HEX_DIGEST }), acceptanceReceiptRoot: root })

    await expect(f.getOnMessage()({ updateId: 42, messageId: "43", userId: "42", chatId: "42", text: "fail" })).rejects.toThrow("Telegram unavailable")

    expect(readLedger(root)[0]).toMatchObject({ status: "error", errorCategory: "Error", providerInvocationCount: 1, toolInvocationCount: 1, deliveryCount: 0, deliveries: [] })
  })

  it("separates opaque friend and session identity across bot-token rotation", async () => {
    const first = fixture({ botToken: "old-token" })
    const rotated = fixture({ botToken: "rotated-token" })
    await first.getOnMessage()({ updateId: 1, messageId: "1", userId: "42", chatId: "42", text: "before" })
    await rotated.getOnMessage()({ updateId: 2, messageId: "2", userId: "42", chatId: "42", text: "after" })

    const firstTurn = first.runTurn.mock.calls[0]![0]
    const rotatedTurn = rotated.runTurn.mock.calls[0]![0]
    expect(rotatedTurn.friendId).not.toBe(firstTurn.friendId)
    expect(rotatedTurn.sessionKey).not.toBe(firstTurn.sessionKey)
    expect(rotatedTurn.identity).not.toEqual(firstTurn.identity)
  })

  it("routes callback updates only through the approval transport", async () => {
    const f = fixture()
    const update = { update_id: 10, callback_query: { id: "cb", from: { id: 42 }, data: "opaque" } }
    await expect(f.getOnUpdate()(update)).resolves.toBe(true)
    expect(f.approvalTransport.handleUpdate).toHaveBeenCalledWith(update)
    expect(f.runTurn).not.toHaveBeenCalled()
  })

  it("reconciles approvals before polling and stops both poll and API", async () => {
    const f = fixture()
    await f.app.run()
    expect(f.approvalTransport.reconcileExpired).toHaveBeenCalledBefore(f.poll.run as any)
    await f.app.stop()
    await f.app.stop()
    expect(f.poll.stop).toHaveBeenCalledOnce()
    expect(f.api.stop).toHaveBeenCalledOnce()
  })

  it("reconciles expired approvals while polling stays up and stops scheduling on shutdown", async () => {
    vi.useFakeTimers()
    let finishPolling!: () => void
    const f = fixture({
      pollRun: () => new Promise<void>((resolve) => { finishPolling = resolve }),
    })

    const running = f.app.run()
    await vi.advanceTimersByTimeAsync(0)
    expect(f.approvalTransport.reconcileExpired).toHaveBeenCalledTimes(1)

    await vi.advanceTimersByTimeAsync(3_000)
    expect(f.approvalTransport.reconcileExpired).toHaveBeenCalledTimes(4)

    const stopping = f.app.stop()
    await vi.advanceTimersByTimeAsync(2_000)
    expect(f.approvalTransport.reconcileExpired).toHaveBeenCalledTimes(6)
    finishPolling()
    await stopping
    await running
    expect(f.approvalTransport.reconcileExpired).toHaveBeenCalledTimes(7)
    vi.useRealTimers()
  })

  it("keeps reconciliation on absolute one-second deadlines after a delayed prior pass", async () => {
    vi.useFakeTimers()
    let releaseReconcile!: () => void
    let finishPolling!: () => void
    const f = fixture({ pollRun: () => new Promise<void>((resolve) => { finishPolling = resolve }) })
    f.approvalTransport.reconcileExpired
      .mockResolvedValueOnce(undefined)
      .mockImplementationOnce(() => new Promise<void>((resolve) => { releaseReconcile = resolve }))
      .mockResolvedValue(undefined)

    const running = f.app.run()
    await vi.advanceTimersByTimeAsync(1_000)
    expect(f.approvalTransport.reconcileExpired).toHaveBeenCalledTimes(2)
    await vi.advanceTimersByTimeAsync(800)
    releaseReconcile()
    await vi.advanceTimersByTimeAsync(199)
    expect(f.approvalTransport.reconcileExpired).toHaveBeenCalledTimes(2)
    await vi.advanceTimersByTimeAsync(1)
    expect(f.approvalTransport.reconcileExpired).toHaveBeenCalledTimes(3)

    const stopping = f.app.stop()
    finishPolling()
    await stopping
    await running
    vi.useRealTimers()
  })

  it("keeps expiry reconciliation alive after redacted Error and non-Error failures", async () => {
    vi.useFakeTimers()
    let finishPolling!: () => void
    const f = fixture({ pollRun: () => new Promise<void>((resolve) => { finishPolling = resolve }) })
    f.approvalTransport.reconcileExpired
      .mockResolvedValueOnce(undefined)
      .mockRejectedValueOnce(new Error("synthetic expiry failure"))
      .mockRejectedValueOnce("synthetic non-error failure")
      .mockResolvedValue(undefined)

    const running = f.app.run()
    await vi.advanceTimersByTimeAsync(3_000)
    expect(f.approvalTransport.reconcileExpired).toHaveBeenCalledTimes(4)

    const stopping = f.app.stop()
    finishPolling()
    await stopping
    await running
    vi.useRealTimers()
  })

  it("keeps the absolute one-second observer cadence through repeated reconciliation failures", async () => {
    vi.useFakeTimers()
    let finishPolling!: () => void
    const f = fixture({ pollRun: () => new Promise<void>((resolve) => { finishPolling = resolve }) })
    f.approvalTransport.reconcileExpired
      .mockResolvedValueOnce(undefined)
      .mockRejectedValue(new Error("one approval terminalization remains unavailable"))

    const running = f.app.run()
    await vi.advanceTimersByTimeAsync(5_000)
    expect(f.approvalTransport.reconcileExpired).toHaveBeenCalledTimes(6)

    const stopping = f.app.stop()
    finishPolling()
    await stopping
    await running
    vi.useRealTimers()
  })

  it("starts polling and the absolute observer when startup reconciliation fails", async () => {
    vi.useFakeTimers()
    let finishPolling!: () => void
    const f = fixture({ pollRun: () => new Promise<void>((resolve) => { finishPolling = resolve }) })
    f.approvalTransport.reconcileExpired.mockRejectedValueOnce(new Error("startup edit unavailable")).mockResolvedValue(undefined)
    const running = f.app.run()
    await vi.advanceTimersByTimeAsync(0)
    expect(f.poll.run).toHaveBeenCalledOnce()
    await vi.advanceTimersByTimeAsync(2_000)
    expect(f.approvalTransport.reconcileExpired).toHaveBeenCalledTimes(3)
    const stopping = f.app.stop()
    finishPolling()
    await stopping
    await running
    vi.useRealTimers()
  })

  it("joins an in-flight reconciliation before closing transport resources", async () => {
    vi.useFakeTimers()
    let releaseReconcile!: () => void
    let finishPolling!: () => void
    const approvalRuntime = {
      transport: {
        sendApproval: vi.fn(), handleUpdate: vi.fn(), terminalizeRecovered: vi.fn(),
        reconcileExpired: vi.fn()
          .mockResolvedValueOnce(undefined)
          .mockImplementationOnce(() => new Promise<void>((resolve) => { releaseReconcile = resolve })),
      },
      coordinator: vi.fn(), recover: vi.fn(), close: vi.fn(),
    }
    const f = fixture({ approvalRuntime, pollRun: () => new Promise<void>((resolve) => { finishPolling = resolve }) })
    const running = f.app.run()
    await vi.waitFor(() => expect(approvalRuntime.transport.reconcileExpired).toHaveBeenCalledTimes(1))
    await vi.advanceTimersByTimeAsync(1_000)
    const stopping = f.app.stop()
    expect(approvalRuntime.close).not.toHaveBeenCalled()
    releaseReconcile()
    finishPolling()
    await stopping
    expect(approvalRuntime.close).toHaveBeenCalledOnce()
    await running
    vi.useRealTimers()
  })

  it("keeps the one-second expiry observer alive until polling shutdown joins and performs a final pass", async () => {
    vi.useFakeTimers()
    let finishPolling!: () => void
    const f = fixture({ pollRun: () => new Promise<void>((resolve) => { finishPolling = resolve }) })
    const running = f.app.run()
    await vi.advanceTimersByTimeAsync(0)
    const stopping = f.app.stop()
    await vi.advanceTimersByTimeAsync(2_000)
    expect(f.approvalTransport.reconcileExpired.mock.calls.length).toBeGreaterThanOrEqual(3)
    finishPolling()
    await stopping
    await running
    expect(f.approvalTransport.reconcileExpired.mock.calls.length).toBeGreaterThanOrEqual(4)
    vi.useRealTimers()
  })

  it("joins an active callback dispatch before closing the approval journal or API", async () => {
    let releaseDecision!: () => void
    const approvalRuntime = {
      transport: {
        sendApproval: vi.fn(), terminalizeRecovered: vi.fn(), reconcileExpired: vi.fn(async () => undefined),
        handleUpdate: vi.fn(() => new Promise<{ handled: boolean; accepted: boolean; reason: string }>((resolve) => {
          releaseDecision = () => resolve({ handled: true, accepted: true, reason: "accepted" })
        })),
      },
      coordinator: vi.fn(), recover: vi.fn(), close: vi.fn(),
    }
    const f = fixture({ approvalRuntime })
    ;(f.poll.run as any).mockImplementation(async () => {
      await f.getOnUpdate()({ update_id: 1, callback_query: { id: "decision", from: { id: 42 } } })
    })

    const running = f.app.run()
    await vi.waitFor(() => expect(approvalRuntime.transport.handleUpdate).toHaveBeenCalledOnce())
    const stopping = f.app.stop()
    await Promise.resolve()

    expect(f.api.stop).not.toHaveBeenCalled()
    expect(approvalRuntime.close).not.toHaveBeenCalled()
    releaseDecision()
    await running
    await stopping
    expect(f.api.stop).toHaveBeenCalledOnce()
    expect(approvalRuntime.close).toHaveBeenCalledOnce()
  })

  it("deduplicates concurrent run calls and still closes after a failed startup lifecycle", async () => {
    let finishPolling!: () => void
    const f = fixture({ pollRun: () => new Promise<void>((resolve) => { finishPolling = resolve }) })
    const first = f.app.run()
    const second = f.app.run()
    expect(second).toBe(first)
    await vi.waitFor(() => expect(f.poll.run).toHaveBeenCalledOnce())
    const stopping = f.app.stop()
    finishPolling()
    await stopping
    await first

    const approvalRuntime = {
      transport: {
        sendApproval: vi.fn(), handleUpdate: vi.fn(), terminalizeRecovered: vi.fn(), reconcileExpired: vi.fn(),
      },
      coordinator: vi.fn(), recover: vi.fn(), close: vi.fn(),
    }
    const failed = createTelegramSenseApp({
      agentName: "slugger",
      credentials: { botToken: "test-token", authorizedUserId: "42", authorizedChatId: "42" },
      identityKey: "k".repeat(43),
      migrateIdentity: async () => { throw new Error("synthetic startup failure") },
      api: { request: vi.fn(), stop: vi.fn() },
      offsetStore: { load: () => 0, save: vi.fn() },
      createLongPoll: () => ({ pollOnce: vi.fn(), run: vi.fn(), stop: vi.fn() }),
      approvalRuntime,
    })
    await expect(failed.run()).rejects.toThrow("synthetic startup failure")
    await expect(failed.stop()).resolves.toBeUndefined()
    expect(approvalRuntime.close).toHaveBeenCalledOnce()

    const neverStarted = fixture()
    await expect(neverStarted.app.stop()).resolves.toBeUndefined()
    expect(neverStarted.api.stop).toHaveBeenCalledOnce()
  })

  it.each([new Error("Unraid offline"), "Unraid offline"])('keeps Telegram available when routine recovery needs later inspection for $failure', async (failure) => {
    const recoverRoutineActions = vi.fn(async () => { throw failure })
    const poll = { pollOnce: vi.fn(), run: vi.fn(async () => undefined), stop: vi.fn() }
    const approvalRuntime = {
      transport: { sendApproval: vi.fn(), handleUpdate: vi.fn(), terminalizeRecovered: vi.fn(), reconcileExpired: vi.fn(async () => undefined) },
      coordinator: vi.fn(), recover: vi.fn(async () => undefined), close: vi.fn(), legacySubjects: vi.fn(() => []), migrateIdentity: vi.fn(),
    }
    const app = createTelegramSenseApp({
      ownerSession: butlerOwnerSession,
      agentName: "sanctuary",
      credentials: { botToken: "test-token", authorizedUserId: "42", authorizedChatId: "42" },
      identityKey: "k".repeat(43),
      _agentRoot: fs.mkdtempSync(path.join(os.tmpdir(), "telegram-routine-recovery-")),
      productContext: { sanctuary: { recoverRoutineActions } } as never,
      migrateIdentity: async () => undefined,
      api: { request: vi.fn(), stop: vi.fn() },
      offsetStore: { load: () => 0, save: vi.fn() },
      createLongPoll: () => poll,
      approvalRuntime: approvalRuntime as never,
      _createInteractiveControl: (() => ({ socketPath: "unused", start: vi.fn(), stop: vi.fn() })) as never,
    })
    await expect(app.run()).resolves.toBeUndefined()
    expect(recoverRoutineActions).toHaveBeenCalledOnce()
    expect(poll.run).toHaveBeenCalledOnce()
    await app.stop()
  })

  it("recovers through the owner session, and starts when the product has nothing to recover", async () => {
    const productContext = { answerGates: {} }
    const recover = vi.fn(async () => undefined)
    const { recover: _recover, ...withoutRecovery } = butlerOwnerSession
    for (const ownerSession of [{ ...butlerOwnerSession, recover }, withoutRecovery]) {
      const poll = { pollOnce: vi.fn(), run: vi.fn(async () => undefined), stop: vi.fn() }
      const app = createTelegramSenseApp({
        ownerSession,
        agentName: "sanctuary",
        credentials: { botToken: "test-token", authorizedUserId: "42", authorizedChatId: "42" },
        identityKey: "k".repeat(43),
        _agentRoot: fs.mkdtempSync(path.join(os.tmpdir(), "telegram-recovery-hook-")),
        productContext,
        migrateIdentity: async () => undefined,
        api: { request: vi.fn(), stop: vi.fn() },
        offsetStore: { load: () => 0, save: vi.fn() },
        createLongPoll: () => poll,
        approvalRuntime: {
          transport: { sendApproval: vi.fn(), handleUpdate: vi.fn(), terminalizeRecovered: vi.fn(), reconcileExpired: vi.fn(async () => undefined) },
          coordinator: vi.fn(), recover: vi.fn(async () => undefined), close: vi.fn(), legacySubjects: vi.fn(() => []), migrateIdentity: vi.fn(),
        } as never,
        _createInteractiveControl: (() => ({ socketPath: "unused", start: vi.fn(), stop: vi.fn() })) as never,
      })
      await app.run()
      expect(poll.run).toHaveBeenCalledOnce()
      await app.stop()
    }
    expect(recover).toHaveBeenCalledExactlyOnceWith(productContext)
    await expect(butlerOwnerSession.recover!({})).resolves.toBeUndefined()
  })

  it("never stops the one-second observer after persistent reconciliation failures", async () => {
    vi.useFakeTimers()
    let finishPolling!: () => void
    const f = fixture({ pollRun: () => new Promise<void>((resolve) => { finishPolling = resolve }) })
    f.approvalTransport.reconcileExpired
      .mockResolvedValueOnce(undefined)
      .mockRejectedValue(new Error("persistent failure"))
    const running = f.app.run()
    await vi.advanceTimersByTimeAsync(40_000)
    expect(f.approvalTransport.reconcileExpired).toHaveBeenCalledTimes(41)
    const stopping = f.app.stop()
    finishPolling()
    await stopping
    await running
    vi.useRealTimers()
  })

  it("recovers interrupted approval decisions before expiring prompts or polling", async () => {
    const order: string[] = []
    const approvalRuntime = {
      transport: {
        sendApproval: vi.fn(),
        handleUpdate: vi.fn(),
        reconcileExpired: vi.fn(async () => { order.push("reconcile") }),
        terminalizeRecovered: vi.fn(),
      },
      coordinator: vi.fn(),
      recover: vi.fn(async () => { order.push("recover") }),
      close: vi.fn(),
    }
    const f = fixture({ approvalRuntime })
    ;(f.poll.run as any).mockImplementation(async () => { order.push("poll") })

    await f.app.run()

    expect(order).toEqual(["recover", "reconcile", "poll", "reconcile"])
  })

  it("supports proactive private delivery through the same bounded formatter", async () => {
    const f = fixture()
    await f.app.sendProactive("Array recovered")
    expect(f.api.request).toHaveBeenCalledWith("sendMessage", {
      chat_id: "42",
      text: "Array recovered",
      parse_mode: "HTML",
    }, undefined)
    const root = path.join(f.agentRoot, "state", "telegram", "effects")
    const artifact = JSON.parse(fs.readFileSync(path.join(root, fs.readdirSync(root)[0]!), "utf8"))
    expect(artifact).toMatchObject({ authorClass: "butler", effect: { kind: "text", text: "Array recovered" }, parts: [{ state: "session_recorded", messageId: 71 }] })
  })

  it("does not send a proactive message that repeats the one just sent", async () => {
    const f = fixture()
    const probe = (clock: string) => `Fresh probe at ${clock} UTC confirms media, books, requests, and readarr all returning status 0.`
    await f.app.sendProactive(probe("05:16:08"))
    // Same sentence, new clock reading — the shape of the storm Ari actually got.
    await f.app.sendProactive(probe("05:16:37"))
    const sends = f.api.request.mock.calls.filter(([method]: [string]) => method === "sendMessage")
    expect(sends).toHaveLength(1)
    // A genuinely different message still goes out.
    await f.app.sendProactive("Books went offline; I restarted calibre-web.")
    expect(f.api.request.mock.calls.filter(([method]: [string]) => method === "sendMessage")).toHaveLength(2)
  })

  it("records one event-generation owner decision through the existing effect and Telegram session", async () => {
    const f = fixture()
    await f.app.sendExternalEventDecision({ source: "sanctuary-health", eventId: "container:books", generation: 4, text: "Books is still down. I’m looking into it." })
    await f.app.sendExternalEventDecision({ source: "sanctuary-health", eventId: "container:books", generation: 4, text: "Books is still down. I’m looking into it." })

    expect(f.api.request).toHaveBeenCalledTimes(1)
    const effectRoot = path.join(f.agentRoot, "state", "telegram", "effects")
    const artifact = JSON.parse(fs.readFileSync(path.join(effectRoot, fs.readdirSync(effectRoot)[0]!), "utf8"))
    expect(artifact).toMatchObject({ idempotencyKey: 'external-event:["sanctuary-health","container:books",4]', authorClass: "butler", parts: [{ state: "session_recorded", messageId: 71 }] })
    const sessionRoot = path.join(f.agentRoot, "state", "sessions")
    const sessionFile = fs.readdirSync(sessionRoot, { recursive: true }).find((entry) => String(entry).endsWith(".json"))
    expect(sessionFile).toBeDefined()
    const session = JSON.parse(fs.readFileSync(path.join(sessionRoot, String(sessionFile)), "utf8"))
    expect(session.events.filter((event: any) => event.content === "Books is still down. I’m looking into it.")).toHaveLength(1)
  })

  // 2026-10-24: one health sweep failed four addresses at once and Ari got two near-identical warnings two minutes apart,
  // one keyed to readarr generation 13 and one to requests generation 15, from the same batched turn.
  it("sends one owner message for a batch: a later decision for another event in the batch is covered by the first", async () => {
    const events: Array<{ event: string; meta: Record<string, unknown> }> = []
    setRuntimeLogger(createLogger({ sinks: [(entry) => { events.push({ event: entry.event, meta: entry.meta as Record<string, unknown> }) }] }))
    try {
      const f = fixture()
      const member = (host: string, generation: number) => ({ source: "sanctuary-health", eventId: `endpoint:https://${host}.example.home/`, generation })
      const batch = [member("books", 11), member("media", 12), member("readarr", 13), member("requests", 15)]
      const relatedTo = (index: number) => batch.filter((_, other) => other !== index)
      const first = await f.app.sendExternalEventDecision({ ...batch[2]!, relatedEvents: relatedTo(2), text: "Every public address is down at once; the house looks offline." })
      const second = await f.app.sendExternalEventDecision({ ...batch[3]!, relatedEvents: relatedTo(3), text: "This is the requests address, the same observation as readarr, inside the whole-house blackout." })

      const readarrKey = 'external-event:["sanctuary-health","endpoint:https://readarr.example.home/",13]'
      expect(first).toEqual({ status: "sent", effectKey: readarrKey })
      expect(second).toEqual({ status: "covered", effectKey: readarrKey })
      const sends = f.api.request.mock.calls.filter(([method]: [string]) => method === "sendMessage")
      expect(sends).toHaveLength(1)
      expect(events.find((entry) => entry.event === "senses.telegram_external_event_decision_covered")?.meta).toMatchObject({ coveredBy: readarrKey })
    } finally {
      setRuntimeLogger(null)
    }
  })

  // The same incident's readarr receipt was retried three more times after its warning had gone out.
  it("settles a retry of an already-delivered decision without sending again, even when reworded", async () => {
    const f = fixture()
    const event = { source: "sanctuary-health", eventId: "endpoint:https://readarr.example.home/", generation: 13 }
    await expect(f.app.sendExternalEventDecision({ ...event, text: "Every public address is down at once." })).resolves.toEqual({ status: "sent", effectKey: expect.any(String) })
    await expect(f.app.sendExternalEventDecision({ ...event, text: "Re-checked: every public address is still down.", signal: new AbortController().signal })).resolves.toEqual({ status: "already_sent", effectKey: 'external-event:["sanctuary-health","endpoint:https://readarr.example.home/",13]' })
    expect(f.api.request.mock.calls.filter(([method]: [string]) => method === "sendMessage").map(([, body]: [string, any]) => body.text)).toEqual(["Every public address is down at once."])
  })

  it("hands a retried decision whose first send is in doubt back to the effect journal instead of sending a reworded copy", async () => {
    let failing = true
    const api = { request: vi.fn(async (method: string) => { if (failing && method === "sendMessage") throw new Error("telegram down"); return { message_id: 73 } }), stop: vi.fn() }
    const f = fixture({ api: api as any })
    const event = { source: "sanctuary-health", eventId: "endpoint:books", generation: 2 }
    await expect(f.app.sendExternalEventDecision({ ...event, text: "Books is down." })).rejects.toThrow("telegram down")
    failing = false
    await expect(f.app.sendExternalEventDecision({ ...event, text: "Books is still down." })).rejects.toThrow("indeterminate")
    expect(api.request.mock.calls.filter(([method]) => method === "sendMessage").map(([, body]: any) => body.text)).toEqual(["Books is down."])
  })

  it("rejects a malformed related event identity before any Telegram effect", async () => {
    const f = fixture()
    await expect(f.app.sendExternalEventDecision({ source: "source", eventId: "event", generation: 1, relatedEvents: [{ source: "source", eventId: "other", generation: 0 }], text: "report" })).rejects.toThrow("identity is invalid")
    expect(f.api.request).not.toHaveBeenCalled()
  })

  // 2026-10-11: Ari handed his chat to Sam, and two Jellyfin outage notes landed in her movie chat.
  it("holds house notices while Ari's chat is handed to someone else, then sends them after the window", async () => {
    const handedAt = Date.parse("2026-10-11T04:27:28.812Z")
    vi.useFakeTimers({ toFake: ["Date"] })
    vi.setSystemTime(handedAt + 64 * 60 * 1000)
    try {
      const f = fixture()
      const subject = opaqueTelegramSubject("k".repeat(43), "test-token", "42", "42")
      const sessionPath = getSenseSessionPath("slugger", `telegram-user:${subject}`, "telegram", `telegram:${subject}`, f.agentRoot)
      fs.mkdirSync(path.dirname(sessionPath), { recursive: true })
      fs.writeFileSync(sessionPath, JSON.stringify({
        version: 2,
        events: [{
          id: "evt-000001", sequence: 1, role: "user", content: "hello pal! I’m going to hand you to my wife, Sam. say hi to her!", name: null, toolCallId: null, toolCalls: [], attachments: [],
          time: { authoredAt: null, authoredAtSource: "unknown", observedAt: new Date(handedAt).toISOString(), observedAtSource: "ingest", recordedAt: new Date(handedAt).toISOString(), recordedAtSource: "save" },
          relations: { replyToEventId: null, threadRootEventId: null, references: [], toolCallId: null, supersedesEventId: null, redactsEventId: null },
          provenance: { captureKind: "live", legacyVersion: null, sourceMessageIndex: null },
        }],
        projection: { eventIds: ["evt-000001"], trimmed: false, maxTokens: null, contextMargin: null, inputTokens: null, projectedAt: null },
        lastUsage: null,
        state: { mustResolveBeforeHandoff: false, lastFriendActivityAt: null },
      }))
      const sends = () => f.api.request.mock.calls.filter(([method]: [string]) => method === "sendMessage").map(([, body]: [string, any]) => body.text)

      await f.app.sendExternalEventDecision({ source: "sanctuary-health", eventId: "endpoint:media", generation: 23, text: "The shelf is down." })
      await expect(f.app.sendExternalEventDecision({ source: "sanctuary-health", eventId: "endpoint:media", generation: 23, text: "The shelf is down." })).resolves.toMatchObject({ status: "already_sent" })
      // A held notice already speaks for the rest of its batch.
      await expect(f.app.sendExternalEventDecision({ source: "sanctuary-health", eventId: "endpoint:books", generation: 9, relatedEvents: [{ source: "sanctuary-health", eventId: "endpoint:media", generation: 23 }], text: "Books is down too." })).resolves.toMatchObject({ status: "covered" })
      await f.app.sendProactive("Self-recovered; the shelf was down for about 15 minutes.")
      // Held during the handoff, so the caller learns it was not sent.
      await expect(f.app.sendOwnerNotice({ noticeId: "restart:sonarr", text: "Sonarr restarted itself." })).resolves.toBe("not_sent")
      // Now-or-never is dropped, not held (the held count below stays three).
      await expect(f.app.sendOwnerNotice({ noticeId: "outage", text: "iMessage is down.", nowOrNever: true })).resolves.toBe("not_sent")
      await f.app.sendOwnerNotice({ noticeId: "restart:sonarr", text: "Sonarr restarted itself." })
      // A delegated command's notice can't wait and can't go to Sam, so it is refused, and so is the command.
      await expect(f.app.sendOwnerNotice({ noticeId: "delegated:task-9", text: "Delegated command ran." })).rejects.toThrow("handed to someone else")
      expect(sends()).toEqual([])
      // Sam's next message gets its reply, and the notices keep waiting.
      await f.getOnMessage()({ updateId: 90, messageId: "91", userId: "42", chatId: "42", text: "something silly please" })
      expect(sends()).toEqual(["All systems nominal."])
      expect(JSON.parse(fs.readFileSync(path.join(f.agentRoot, "state", "telegram", "held-owner-notices.json"), "utf8"))).toHaveLength(3)

      vi.setSystemTime(Date.now() + 2 * 60 * 60 * 1000 + 1)
      await f.app.sendExternalEventDecision({ source: "sanctuary-health", eventId: "endpoint:books", generation: 1, text: "Books is back." })
      // Everything held goes out as one message, and a retried decision still finds its own inside it.
      const after = ["All systems nominal.", "Earlier:\n• The shelf is down.\n• Self-recovered; the shelf was down for about 15 minutes.\n• Sonarr restarted itself.", "Books is back."]
      expect(sends()).toEqual(after)
      await expect(f.app.sendExternalEventDecision({ source: "sanctuary-health", eventId: "endpoint:media", generation: 23, text: "The shelf is still down." })).resolves.toMatchObject({ status: "already_sent" })
      expect(sends()).toEqual(after)
      expect(JSON.parse(fs.readFileSync(path.join(f.agentRoot, "state", "telegram", "held-owner-notices.json"), "utf8"))).toEqual([])
    } finally {
      vi.useRealTimers()
    }
  })

  it("sends every unprompted message when it comes, at any hour and however many went out that day", async () => {
    vi.useFakeTimers({ toFake: ["Date"] })
    vi.setSystemTime(Date.parse("2026-10-20T07:00:00.000Z")) // midnight in Los Angeles
    try {
      const f = fixture({})
      const notes = Array.from({ length: 12 }, (_, n) => `Note ${n}.`)
      for (const note of notes) await f.app.sendProactive(note)
      await expect(f.app.sendOwnerNotice({ noticeId: "night-1", text: "iMessage is down.", nowOrNever: true })).resolves.toBe("sent")
      const sends = f.api.request.mock.calls.filter(([method]: [string]) => method === "sendMessage").map(([, body]: [string, any]) => body.text)
      expect(sends).toEqual([...notes, "iMessage is down."])
      expect(fs.existsSync(path.join(f.agentRoot, "state", "telegram", "held-owner-notices.json"))).toBe(false)
    } finally {
      vi.useRealTimers()
    }
  })

  // Ari, 2026-11-22: "my desired end state is to only be getting notifications on my phone by the one primary bot".
  describe("with an owner route to the primary agent", () => {
    const sends = (f: ReturnType<typeof fixture>) => f.api.request.mock.calls.filter(([method]: [string]) => method === "sendMessage").map(([, body]: [string, any]) => body.text)
    const heldPath = (f: ReturnType<typeof fixture>) => path.join(f.agentRoot, "state", "telegram", "held-owner-notices.json")

    // A delegated command runs with the owner's authority, and it runs only once this notice has reached the owner's own chat
    // (delegated-command.ts). So the notice skips the route (which would hand it to the peer that sent the command) and every
    // hold, and a notice that can't be sent throws, so the command is refused.
    describe("a delegated command's audit notice", () => {
      const bodies = (f: ReturnType<typeof fixture>) => f.api.request.mock.calls.filter(([method]: [string]) => method === "sendMessage").map(([, body]: [string, any]) => body)

      it("goes to Telegram silently, never to the primary agent", async () => {
        const ownerRoute = vi.fn(async () => ({ status: "delivered" as const }))
        const f = fixture({ ownerRoute })
        await f.app.sendDelegatedAuditNotice({ noticeId: "delegated:cmd-1", text: "Slugger asked me, on your behalf, to restart Plex.", signal: new AbortController().signal })
        expect(ownerRoute).not.toHaveBeenCalled()
        expect(bodies(f)).toEqual([expect.objectContaining({ text: "Slugger asked me, on your behalf, to restart Plex.", disable_notification: true })])
        // A notice that must go now or never is dropped rather than handed to the primary agent.
        await expect(f.app.sendOwnerNotice({ noticeId: "owner-channel-outage:x:down", text: "iMessage is down.", nowOrNever: true })).resolves.toBe("not_sent")
        expect(ownerRoute).not.toHaveBeenCalled()
        // Any other owner notice still goes to the primary agent.
        await f.app.sendOwnerNotice({ noticeId: "failure-fixed:7", text: "Plex is back up." })
        expect(ownerRoute).toHaveBeenCalledTimes(1)
      })

      it("is sent, not held, while the primary agent can't be reached", async () => {
        const ownerRoute = vi.fn(async () => ({ status: "unreachable" as const, detail: "connect ECONNREFUSED" }))
        const f = fixture({ ownerRoute })
        await f.app.sendDelegatedAuditNotice({ noticeId: "delegated:cmd-2", text: "A peer asked me to restart Plex." })
        expect(ownerRoute).not.toHaveBeenCalled()
        expect(bodies(f)).toEqual([expect.objectContaining({ text: "A peer asked me to restart Plex.", disable_notification: true })])
        expect(fs.existsSync(heldPath(f))).toBe(false)
      })

      it("is sent with sound when there is no route", async () => {
        const f = fixture({})
        await f.app.sendDelegatedAuditNotice({ noticeId: "delegated:cmd-3", text: "A peer asked me to restart Plex." })
        const [body] = bodies(f)
        expect(body).toMatchObject({ text: "A peer asked me to restart Plex." })
        expect(body).not.toHaveProperty("disable_notification")
      })

      it("throws when Telegram refuses it, so the command is refused", async () => {
        const f = fixture({ api: { request: vi.fn(async () => { throw new Error("Bad Gateway") }) } as any })
        await expect(f.app.sendDelegatedAuditNotice({ noticeId: "delegated:cmd-4", text: "A peer asked me to restart Plex." })).rejects.toThrow()
      })

      it("takes the same path when it comes in as an owner notice", async () => {
        const ownerRoute = vi.fn(async () => ({ status: "unreachable" as const, detail: "down" }))
        const f = fixture({ ownerRoute })
        await f.app.sendOwnerNotice({ noticeId: "delegated:cmd-5", text: "A peer asked me to restart Plex." })
        expect(ownerRoute).not.toHaveBeenCalled()
        expect(bodies(f)).toEqual([expect.objectContaining({ disable_notification: true })])
        await expect(f.app.sendDelegatedAuditNotice({ noticeId: " ", text: "x" })).rejects.toThrow()
        await expect(f.app.sendDelegatedAuditNotice({ noticeId: "failure-fixed:1", text: "x" })).rejects.toThrow("delegated")
      })
    })

    it("sends what it starts itself to the primary agent, and keeps replies on Telegram", async () => {
      const ownerRoute = vi.fn(async () => ({ status: "delivered" as const }))
      const f = fixture({ ownerRoute })
      await f.app.sendOwnerNotice({ noticeId: "failure-fixed:7", text: "Plex is back up." })
      await expect(f.app.sendExternalEventDecision({ source: "sanctuary-health", eventId: "endpoint:media", generation: 3, text: "The shelf is down." })).resolves.toMatchObject({ status: "sent" })
      await f.app.sendProactive("Downloads are flowing again.")
      expect(sends(f)).toEqual([])
      expect(ownerRoute.mock.calls.map(([item]: any[]) => [item.critical, item.dedupeKey, item.text])).toEqual([
        [false, "slugger-failure-fixed-7", "Plex is back up."],
        [false, "slugger-sanctuary-health-endpoint-media", "The shelf is down."],
        [false, expect.stringMatching(/^slugger-proactive-/u), "Downloads are flowing again."],
      ])
      // A retry of a routed decision is already sent: the primary agent is not told twice.
      await expect(f.app.sendExternalEventDecision({ source: "sanctuary-health", eventId: "endpoint:media", generation: 3, text: "The shelf is still down." })).resolves.toMatchObject({ status: "already_sent" })
      expect(ownerRoute).toHaveBeenCalledTimes(3)
      await f.getOnMessage()({ updateId: 90, messageId: "91", userId: "42", chatId: "42", text: "how is the house?" })
      expect(sends(f)).toEqual(["All systems nominal."])
    })

    it("while the primary agent can't be reached, sends only urgent messages to Telegram, saying so, and holds the rest until it is back", async () => {
      let reachable = false
      const ownerRoute = vi.fn(async () => reachable ? { status: "delivered" as const } : { status: "unreachable" as const, detail: "connect ECONNREFUSED" })
      const f = fixture({ ownerRoute })
      await f.app.sendOwnerNotice({ noticeId: "failure-fixed:7", text: "Plex is back up." })
      await f.app.sendExternalEventDecision({ source: "sanctuary-health", eventId: "parity:stale-or-failed", generation: 1, text: "The parity check failed." })
      expect(sends(f)).toEqual(["Your main agent can't be reached, so this comes to you directly.\n\nThe parity check failed."])
      expect(JSON.parse(fs.readFileSync(heldPath(f), "utf8"))).toEqual([{ key: "owner-notice:failure-fixed:7", text: "Plex is back up." }])
      // Still unreachable: the held notice stays held and nothing more reaches Telegram.
      await f.app.sendProactive("A second note.")
      expect(sends(f)).toHaveLength(1)
      expect(JSON.parse(fs.readFileSync(heldPath(f), "utf8"))).toHaveLength(2)
      // The same notice again is held once.
      await f.app.sendOwnerNotice({ noticeId: "failure-fixed:7", text: "Plex is back up." })
      expect(JSON.parse(fs.readFileSync(heldPath(f), "utf8"))).toHaveLength(2)

      reachable = true
      await f.app.sendOwnerNotice({ noticeId: "failure-fixed:8", text: "Sonarr is back up." })
      expect(sends(f)).toHaveLength(1)
      expect(JSON.parse(fs.readFileSync(heldPath(f), "utf8"))).toEqual([])
      expect(ownerRoute.mock.calls.slice(-3).map(([item]: any[]) => item.text)).toEqual(["Plex is back up.", "A second note.", "Sonarr is back up."])
    })

    // Chief, 2026-11-22: Slugger and his only watcher run on one Mac, so the Butler watches him from the house server and
    // tells Ari once, on Telegram, when he has been down for 15 minutes, and once, silently, when he is back.
    it("tells the owner once on Telegram when the primary agent has been down three checks in a row, and silently when it is back", async () => {
      let up = false
      const ownerRoute = Object.assign(vi.fn(async () => ({ status: "delivered" as const })), {
        probe: vi.fn(async () => up ? { status: "delivered" as const } : { status: "unreachable" as const, detail: "connect ETIMEDOUT" }),
      })
      const f = fixture({ ownerRoute })
      const bodies = () => f.api.request.mock.calls.filter(([method]: [string]) => method === "sendMessage").map(([, body]: [string, any]) => body)
      await f.app.checkOwnerRoute()
      await f.app.checkOwnerRoute()
      expect(bodies()).toEqual([])
      await f.app.checkOwnerRoute()
      await f.app.checkOwnerRoute()
      expect(bodies().map((body) => body.text)).toEqual(["Your main agent has been unreachable for 15 min, so agents can't reach you that way. What failed: connect ETIMEDOUT"])
      expect(bodies()[0]).not.toHaveProperty("disable_notification")
      up = true
      await f.app.checkOwnerRoute()
      await f.app.checkOwnerRoute()
      expect(bodies()).toHaveLength(2)
      expect(bodies()[1]).toMatchObject({ disable_notification: true })
      expect(String(bodies()[1].text)).toContain("Your main agent is reachable again")
      // A new outage alerts again, and the count survives a restart.
      up = false
      await f.app.checkOwnerRoute()
      await f.app.checkOwnerRoute()
      const restarted = fixture({ ownerRoute, agentRoot: f.agentRoot })
      await restarted.app.checkOwnerRoute()
      expect(restarted.api.request.mock.calls.filter(([method]: [string]) => method === "sendMessage")).toHaveLength(1)
    })

    it("checks every five minutes while it runs, and a failed check does not stop the next", async () => {
      vi.useFakeTimers()
      try {
        let finishPolling!: () => void
        const probe = vi.fn().mockRejectedValueOnce(new Error("probe broke")).mockResolvedValue({ status: "delivered" })
        const f = fixture({ ownerRoute: Object.assign(vi.fn(), { probe }), pollRun: () => new Promise<void>((resolve) => { finishPolling = resolve }) })
        const running = f.app.run()
        await vi.advanceTimersByTimeAsync(5 * 60_000)
        await vi.advanceTimersByTimeAsync(5 * 60_000)
        expect(probe).toHaveBeenCalledTimes(2)
        const stopping = f.app.stop()
        finishPolling()
        await stopping
        await running
        await vi.advanceTimersByTimeAsync(5 * 60_000)
        expect(probe).toHaveBeenCalledTimes(2)
      } finally {
        vi.useRealTimers()
      }
    })

    // 2026-12-18: the Butler offered its four held notices to a dead route on every one-second tick, 1,048 tries in 90 minutes.
    it("offers held notices to a dead route on a backoff, not on every tick, and keeps them until it is back", async () => {
      vi.useFakeTimers()
      try {
        let up = false
        const ownerRoute = vi.fn(async () => up ? { status: "delivered" as const } : { status: "unreachable" as const, detail: "A2A card fetch failed (400 Bad Request)" })
        let finishPolling!: () => void
        const f = fixture({ ownerRoute, pollRun: () => new Promise<void>((resolve) => { finishPolling = resolve }) })
        fs.mkdirSync(path.dirname(heldPath(f)), { recursive: true })
        fs.writeFileSync(heldPath(f), JSON.stringify([{ key: "owner-notice:house-sweep:a", text: "Sweep A." }, { key: "owner-notice:house-sweep:b", text: "Sweep B." }]))
        const running = f.app.run()
        await vi.advanceTimersByTimeAsync(10 * 60_000)
        // Startup, then 30s, 1.5, 3.5 and 7.5 minutes: five passes of two notices in ten minutes of one-second ticks.
        expect(ownerRoute).toHaveBeenCalledTimes(10)
        expect(JSON.parse(fs.readFileSync(heldPath(f), "utf8"))).toHaveLength(2)
        up = true
        await vi.advanceTimersByTimeAsync(8 * 60_000)
        expect(JSON.parse(fs.readFileSync(heldPath(f), "utf8"))).toEqual([])
        expect(sends(f)).toEqual([])
        const stopping = f.app.stop()
        finishPolling()
        await stopping
        await running
      } finally {
        vi.useRealTimers()
      }
    })

    // 2026-11-25: a "back" notice stuck half-sent, and the Butler tried it again every five minutes for a month instead of watching.
    it("tells the owner about the next outage even when the last \"back\" notice failed", async () => {
      let up = true
      const f = fixture({ ownerRoute: Object.assign(vi.fn(), { probe: async () => up ? { status: "delivered" as const } : { status: "unreachable" as const, detail: "A2A to https://peer: refused" } }) })
      const record = path.join(f.agentRoot, "state", "telegram", "owner-route-watch.json")
      fs.mkdirSync(path.dirname(record), { recursive: true })
      fs.writeFileSync(record, JSON.stringify({ failures: 3, alertedAt: "2026-11-25T08:10:38.640Z" }))
      f.api.request.mockRejectedValueOnce(new Error("socket closed"))
      await expect(f.app.checkOwnerRoute()).rejects.toThrow()
      await f.app.checkOwnerRoute()
      up = false
      for (let check = 0; check < 3; check++) await f.app.checkOwnerRoute()
      expect(f.api.request).toHaveBeenLastCalledWith("sendMessage", expect.objectContaining({ text: expect.stringContaining("What failed: A2A to https://peer: refused") }), undefined)
    })

    it("reads a damaged watch record as no failures yet", async () => {
      const f = fixture({ ownerRoute: Object.assign(vi.fn(), { probe: async () => ({ status: "unreachable" as const, detail: "down" }) }) })
      fs.mkdirSync(path.join(f.agentRoot, "state", "telegram"), { recursive: true })
      fs.writeFileSync(path.join(f.agentRoot, "state", "telegram", "owner-route-watch.json"), JSON.stringify({ failures: "two", alertedAt: 5 }))
      await f.app.checkOwnerRoute()
      expect(JSON.parse(fs.readFileSync(path.join(f.agentRoot, "state", "telegram", "owner-route-watch.json"), "utf8"))).toEqual({ failures: 1, alertedAt: null })
    })

    it("checks nothing without a route that can be probed", async () => {
      const f = fixture({ ownerRoute: vi.fn(async () => ({ status: "delivered" as const })) })
      await f.app.checkOwnerRoute()
      const plain = fixture()
      await plain.app.checkOwnerRoute()
      expect(f.api.request).not.toHaveBeenCalledWith("sendMessage", expect.anything(), undefined)
    })

    it("sends a critical notice held before the route existed to Telegram, saying so, when the primary agent is down", async () => {
      const f = fixture({ ownerRoute: async () => ({ status: "unreachable" as const, detail: "down" }) })
      fs.mkdirSync(path.dirname(heldPath(f)), { recursive: true })
      fs.writeFileSync(heldPath(f), JSON.stringify([{ key: "external-event:[\"sanctuary-health\",\"disk:sdb:smart\",1]", text: "Disk sdb is failing SMART." }, { key: "owner-notice:x", text: "Quiet note." }]))
      await f.app.sendOwnerNotice({ noticeId: "y", text: "Another quiet note." })
      expect(sends(f)).toEqual(["Your main agent can't be reached, so this comes to you directly.\n\nDisk sdb is failing SMART."])
      expect(JSON.parse(fs.readFileSync(heldPath(f), "utf8")).map((n: any) => n.key)).toEqual(["owner-notice:x", "owner-notice:y"])
    })
  })

  it("hands a held notice that fails to send to the effect journal without failing startup or blocking the next notice", async () => {
    const events: string[] = []
    setRuntimeLogger(createLogger({ sinks: [(entry) => { events.push(entry.event) }] }))
    let failing = true
    const api = { request: vi.fn(async (method: string) => { if (failing && method === "sendMessage") throw new Error("telegram down"); return { message_id: 72 } }), stop: vi.fn() }
    const f = fixture({ api: api as any })
    const heldPath = path.join(f.agentRoot, "state", "telegram", "held-owner-notices.json")
    fs.mkdirSync(path.dirname(heldPath), { recursive: true })
    fs.writeFileSync(heldPath, JSON.stringify([{ key: "external-event:held", text: "The shelf was down." }]))
    try {
      await expect(f.app.run()).resolves.toBeUndefined()
      expect(events).toContain("senses.telegram_held_notice_release_error")
      expect(JSON.parse(fs.readFileSync(heldPath, "utf8"))).toEqual([])
      failing = false
      await f.app.sendOwnerNotice({ noticeId: "after", text: "Next notice." })
      const sent = api.request.mock.calls.filter(([method]) => method === "sendMessage").map(([, body]: any) => body.text)
      expect(sent.at(-1)).toBe("Next notice.")
    } finally {
      await f.app.stop()
      setRuntimeLogger(null)
    }
  })

  it("sends a now-or-never owner notice at once when nothing holds it", async () => {
    const f = fixture()
    try {
      await expect(f.app.sendOwnerNotice({ noticeId: "now-1", text: "Sent now.", nowOrNever: true })).resolves.toBe("sent")
      expect(f.api.request).toHaveBeenCalledTimes(1)
    } finally {
      await f.app.stop()
    }
  })

  it("posts one owner notice per notice id through the effect journal and owner session", async () => {
    const f = fixture()
    await expect(f.app.sendOwnerNotice({ noticeId: "delegated:task-1", text: "Delegated command from you via Claude Code." })).resolves.toBe("sent")
    await f.app.sendOwnerNotice({ noticeId: "delegated:task-1", text: "Delegated command from you via Claude Code." })
    expect(f.api.request).toHaveBeenCalledTimes(1)
    const effectRoot = path.join(f.agentRoot, "state", "telegram", "effects")
    const artifact = JSON.parse(fs.readFileSync(path.join(effectRoot, fs.readdirSync(effectRoot)[0]!), "utf8"))
    expect(artifact).toMatchObject({ idempotencyKey: "owner-notice:delegated:task-1", authorClass: "butler", parts: [{ state: "session_recorded" }] })
    await expect(f.app.sendOwnerNotice({ noticeId: "x".repeat(513), text: "notice" })).rejects.toThrow("notice id is invalid")
    await expect(f.app.sendOwnerNotice({ noticeId: "n", text: "  " })).rejects.toThrow("owner notice")
    expect(f.api.request).toHaveBeenCalledTimes(1)
  })

  it("does not collide owner delivery across event sources", async () => {
    const f = fixture()
    await f.app.sendExternalEventDecision({ source: "sanctuary-health", eventId: "books", generation: 1, text: "Health report" })
    await f.app.sendExternalEventDecision({ source: "sanctuary-usenet", eventId: "books", generation: 1, text: "Usenet report" })
    expect(f.api.request).toHaveBeenCalledTimes(2)
    const effectRoot = path.join(f.agentRoot, "state", "telegram", "effects")
    const keys = fs.readdirSync(effectRoot).map((name) => JSON.parse(fs.readFileSync(path.join(effectRoot, name), "utf8")).idempotencyKey)
    expect(new Set(keys).size).toBe(2)
  })

  it("rejects malformed event identities and missing event text before any Telegram effect", async () => {
    const f = fixture()
    for (const input of [
      { source: "x".repeat(513), eventId: "event", generation: 1, text: "report" },
      { source: "source", eventId: "x".repeat(513), generation: 1, text: "report" },
      { source: "source", eventId: "event", generation: 0, text: "report" },
      { source: "source", eventId: "event", generation: 1.5, text: "report" },
    ]) await expect(f.app.sendExternalEventDecision(input)).rejects.toThrow("identity is invalid")
    await expect(f.app.sendExternalEventDecision({ source: "source", eventId: "event", generation: 1, text: "   " })).rejects.toThrow("decision is missing")
    expect(f.api.request).not.toHaveBeenCalled()
  })

  it("delivers an expiry return through the existing authorized effect journal and exact household session", async () => {
    const f = fixture({ authorizeEffect: vi.fn(async () => ({ allowed: true, receiptId: "request-return", expiresAt: new Date(Date.now() + 60_000).toISOString(), transport: { chatId: "888" } })) })
    const obligation = createObligation(f.agentRoot, {
      origin: { friendId: "sibling", channel: "telegram", key: "telegram:777:888" },
      requestId: "request-1",
      content: "Return the movie request outcome",
    })
    const result = await f.app.sendAwaitFollowUp({
      friendId: "sibling",
      channel: "telegram",
      key: "telegram:777:888",
      requestId: "request-1",
      deliveryId: "await:movie:expired",
      content: "Movie request timed out.",
      intent: "generic_outreach",
    })
    expect(result.status).toBe("delivered_now")
    expect(f.api.request).toHaveBeenCalledWith("sendMessage", expect.objectContaining({ chat_id: "888", text: "Movie request timed out." }), undefined)
    const effects = path.join(f.agentRoot, "state", "telegram", "effects")
    const artifact = JSON.parse(fs.readFileSync(path.join(effects, fs.readdirSync(effects)[0]!), "utf8"))
    expect(artifact.idempotencyKey).toMatch(/^await-expiry-follow-up:request-1:/u)
    const sessionPath = getSenseSessionPath("slugger", "sibling", "telegram", "telegram:777:888", f.agentRoot)
    expect(JSON.parse(fs.readFileSync(sessionPath, "utf8")).events).toContainEqual(expect.objectContaining({ content: "Movie request timed out." }))
    expect(readObligation(f.agentRoot, obligation.id)?.status).toBe("fulfilled")
  })

  it("keeps a request obligation pending when its exact Telegram return is not accepted and recorded", async () => {
    const api = { request: vi.fn(async () => { throw new Error("Telegram unavailable") }), stop: vi.fn() }
    const f = fixture({ api, authorizeEffect: vi.fn(async () => ({ allowed: true, receiptId: "request-return", expiresAt: new Date(Date.now() + 60_000).toISOString(), transport: { chatId: "888" } })) })
    const obligation = createObligation(f.agentRoot, {
      origin: { friendId: "sibling", channel: "telegram", key: "telegram:777:888" },
      requestId: "request-crash",
      content: "Return the repair outcome",
    })

    await expect(f.app.sendAwaitFollowUp({ friendId: "sibling", channel: "telegram", key: "telegram:777:888", requestId: "request-crash", content: "Books is back.", intent: "generic_outreach" }))
      .resolves.toMatchObject({ status: "blocked" })
    expect(readObligation(f.agentRoot, obligation.id)?.status).toBe("pending")
  })

  it("does not fulfill a request obligation from a partially recorded multi-part return", async () => {
    const f = fixture()
    const subject = opaqueTelegramSubject("k".repeat(43), "test-token", "42", "42")
    const journal = new FileTelegramEffectJournal(path.join(f.agentRoot, "state", "telegram", "effects"))
    const artifact = prepareTelegramEffect(journal, {
      idempotencyKey: "partial-request-return",
      target: { kind: "approved_relationship", friendId: `telegram-user:${subject}`, sessionKey: `telegram:${subject}`, requestId: "request-partial" },
      authorClass: "butler",
      effect: { kind: "text", text: `${"a".repeat(3_000)} ${"b".repeat(3_000)}` },
      authorization: { allowed: true, receiptId: "request-return", expiresAt: "2099-01-01T00:00:00.000Z", transport: { chatId: "42" } },
    })
    artifact.parts[0] = { ...artifact.parts[0]!, state: "accepted", messageId: 71, attempts: 1 }
    artifact.parts[1] = { ...artifact.parts[1]!, state: "indeterminate", attempts: 1 }
    journal.write(artifact)
    journal.close()
    const obligation = createObligation(f.agentRoot, {
      origin: { friendId: `telegram-user:${subject}`, channel: "telegram", key: `telegram:${subject}` },
      requestId: "request-partial",
      content: "Return the partial result",
    })

    await f.app.run()
    expect(readObligation(f.agentRoot, obligation.id)?.status).toBe("pending")
    await f.app.stop()
  })

  it("treats a reply to an ordinary Butler message as ordinary owner conversation, not an admission decision", async () => {
    const admission = {
      ownerFriendId: "ari",
      resolveOwner: vi.fn(async () => ({ friendId: "ari" })),
      resolveApprovedFriend: vi.fn(async () => null),
      claimFriend: vi.fn(),
      revokeFriend: vi.fn(),
    }
    const f = fixture({
      botToken: "123:test-token",
      admission,
      authorizeEffect: vi.fn(async () => ({ allowed: true, receiptId: "owner-effect", expiresAt: "2099-01-01T00:00:00.000Z", transport: { chatId: "42" } })),
    })
    await f.app.sendProactive("Ordinary status update")
    await f.getOnMessage()({ updateId: 701, messageId: "702", userId: "42", chatId: "42", text: "yes", replyToMessageId: "71" })
    expect(f.runTurn).toHaveBeenCalledOnce()
    expect(admission.claimFriend).not.toHaveBeenCalled()
    await f.app.stop()
  })

  it("does not fulfill an investigating request from accepted interim speech without an exact terminal-return binding", async () => {
    const f = fixture({ authorizeEffect: vi.fn(async () => ({ allowed: true, receiptId: "request-return", expiresAt: new Date(Date.now() + 60_000).toISOString(), transport: { chatId: "888" } })) })
    const obligation = createObligation(f.agentRoot, {
      origin: { friendId: "sibling", channel: "telegram", key: "telegram:777:888" },
      requestId: "request-investigating",
      content: "Repair books and report the verified outcome",
    })

    const effect = await f.app.sendAwaitFollowUp({ friendId: "sibling", channel: "telegram", key: "telegram:777:888", requestId: "different-request", content: "Still investigating.", intent: "generic_outreach" })
    expect(effect.status).toBe("delivered_now")
    expect(readObligation(f.agentRoot, obligation.id)?.status).toBe("pending")

    markObligationReturnReady(f.agentRoot, obligation.id, "unraid-restart:books:verified")
    expect(readObligation(f.agentRoot, obligation.id)?.returnEvidenceRef).toBe("unraid-restart:books:verified")
    expect(markObligationReturnReady(f.agentRoot, obligation.id, "unraid-restart:books:verified").returnEvidenceRef).toBe("unraid-restart:books:verified")
    expect(() => markObligationReturnReady(f.agentRoot, obligation.id, "unraid-restart:books:unverified")).toThrow("already bound")
  })

  it("blocks malformed and unauthorized await returns without sending", async () => {
    const missing = fixture()
    await expect(missing.app.sendAwaitFollowUp({ friendId: "sibling", channel: "telegram", key: "telegram:777:888", content: "Ready", intent: "generic_outreach" })).resolves.toMatchObject({ status: "blocked", detail: expect.stringContaining("request binding") })
    const unauthorized = fixture({ authorizeEffect: vi.fn(async () => { throw new Error("relationship revoked") }) })
    await expect(unauthorized.app.sendAwaitFollowUp({ friendId: "sibling", channel: "telegram", key: "telegram:777:888", requestId: "request-2", content: "Ready", intent: "generic_outreach" })).resolves.toEqual({ status: "blocked", detail: "relationship revoked" })
    expect(missing.api.request).not.toHaveBeenCalled()
    expect(unauthorized.api.request).not.toHaveBeenCalled()
  })

  it.each(["session", "telegram:outdated"])("sends to the owner's one Telegram chat when the caller names it as %s, and settles the request it answers", async (key) => {
    const subject = opaqueTelegramSubject("k".repeat(43), "test-token", "42", "42")
    const friendId = `telegram-user:${subject}`
    const authorize = vi.fn(async () => ({ allowed: true, receiptId: "owner", expiresAt: "2099-01-01T00:00:00.000Z", transport: { chatId: "42" } }))
    const f = fixture({ authorizeRelationshipEffect: authorize })
    const obligation = createObligation(f.agentRoot, { origin: { friendId, channel: "telegram", key }, requestId: "request-owner", content: "Return it" })
    await expect(f.app.sendAwaitFollowUp({ friendId, channel: "telegram", key, requestId: "request-owner", content: "Ready", intent: "generic_outreach" })).resolves.toMatchObject({ status: "delivered_now" })
    expect(authorize).toHaveBeenCalledWith(expect.objectContaining({ target: expect.objectContaining({ friendId, sessionKey: `telegram:${subject}` }) }))
    expect(f.api.request).toHaveBeenCalledWith("sendMessage", expect.objectContaining({ chat_id: "42", text: "Ready" }), undefined)
    expect(readObligation(f.agentRoot, obligation.id)?.status).toBe("fulfilled")
  })

  it("fails closed for await returns aimed at an unrelated relationship", async () => {
    const unrelated = fixture()
    await expect(unrelated.app.sendAwaitFollowUp({ friendId: "sibling", channel: "telegram", key: "telegram:777:888", requestId: "request-unrelated", content: "Ready", intent: "generic_outreach" })).resolves.toMatchObject({ status: "blocked", detail: expect.stringContaining("configured owner") })
    expect(unrelated.api.request).not.toHaveBeenCalled()
  })

  it("refuses recovery of a non-fixed system-failsafe artifact", async () => {
    const f = fixture()
    const subject = opaqueTelegramSubject("k".repeat(43), "test-token", "42", "42")
    const store = new FileTelegramEffectJournal(path.join(f.agentRoot, "state", "telegram", "effects"))
    prepareTelegramEffect(store, {
      idempotencyKey: "system-failsafe:invalid-shape",
      target: { kind: "approved_relationship", friendId: `telegram-user:${subject}`, sessionKey: `telegram:${subject}` },
      authorClass: "system_failsafe",
      effect: { kind: "text", text: "Not the fixed failsafe" },
      authorization: { allowed: true, receiptId: "test", expiresAt: "2099-01-01T00:00:00.000Z", transport: { chatId: "42" } },
    })
    store.close()

    await f.app.run()

    expect(f.api.request).not.toHaveBeenCalled()
  })

  it("runs the verified privileged failsafe through the existing Telegram startup reconciliation and records it once", async () => {
    const eventRoot = fs.mkdtempSync(path.join(os.tmpdir(), "telegram-failsafe-events-"))
    const recordPath = writeEligibleFailsafeRecord(eventRoot)
    const verifyProtectiveState = vi.fn(async () => ({ verified: true, reference: `sabnzbd.queue.paused:${"d".repeat(64)}:2026-08-29T19:55:01.000Z` }))
    const f = fixture({ privilegedFailsafe: { eventRoot, verifyProtectiveState } })

    await f.app.run()
    expect(f.api.request).toHaveBeenCalledTimes(1)
    expect(f.api.request).toHaveBeenCalledWith("sendMessage", expect.objectContaining({ text: FIXED_USENET_SYSTEM_FAILSAFE }), undefined)
    expect(JSON.parse(fs.readFileSync(recordPath, "utf8"))).toMatchObject({ privilegedFailsafe: { artifactId: expect.stringMatching(/^[a-f0-9]{64}$/u), verificationRef: expect.stringContaining("sabnzbd.queue.paused") } })
    await f.app.stop()
    fs.rmSync(eventRoot, { recursive: true, force: true })
  })

  it("keeps Telegram available and records a diagnostic when failsafe verification fails", async () => {
    const eventRoot = fs.mkdtempSync(path.join(os.tmpdir(), "telegram-failsafe-error-"))
    writeEligibleFailsafeRecord(eventRoot)
    const events: string[] = []
    setRuntimeLogger(createLogger({ sinks: [(entry) => { events.push(entry.event) }] }))
    const f = fixture({ privilegedFailsafe: { eventRoot, verifyProtectiveState: vi.fn(async () => { throw new Error("SAB queue unavailable") }) } })
    try {
      await expect(f.app.run()).resolves.toBeUndefined()
      expect(f.api.request).not.toHaveBeenCalled()
      expect(events).toContain("senses.telegram_system_failsafe_error")
    } finally {
      await f.app.stop()
      setRuntimeLogger(null)
      fs.rmSync(eventRoot, { recursive: true, force: true })
    }
  })

  it("records proactive text as a new event when an older assistant event has identical text", async () => {
    const f = fixture()
    const subject = opaqueTelegramSubject("k".repeat(43), "test-token", "42", "42")
    const sessionPath = getSenseSessionPath("slugger", `telegram-user:${subject}`, "telegram", `telegram:${subject}`, f.agentRoot)
    fs.mkdirSync(path.dirname(sessionPath), { recursive: true })
    fs.writeFileSync(sessionPath, JSON.stringify({
      version: 2,
      events: [{
        id: "evt-000001", sequence: 1, role: "assistant", content: "Array recovered", name: null, toolCallId: null, toolCalls: [], attachments: [],
        time: { authoredAt: null, authoredAtSource: "local", observedAt: null, observedAtSource: "local", recordedAt: "2026-08-29T17:00:00.000Z", recordedAtSource: "save" },
        relations: { replyToEventId: null, threadRootEventId: null, references: [], toolCallId: null, supersedesEventId: null, redactsEventId: null },
        provenance: { captureKind: "live", legacyVersion: null, sourceMessageIndex: null },
      }],
      projection: { eventIds: ["evt-000001"], trimmed: false, maxTokens: null, contextMargin: null, inputTokens: null, projectedAt: null },
      lastUsage: null,
      state: { mustResolveBeforeHandoff: false, lastFriendActivityAt: null },
    }))

    await f.app.sendProactive("Array recovered")

    const envelope = JSON.parse(fs.readFileSync(sessionPath, "utf8"))
    expect(envelope.events.map((event: any) => event.content)).toEqual(["Array recovered", "Array recovered"])
    expect(envelope.events[0].relations.references).toEqual([])
    expect(envelope.events[1].relations.references).toEqual(expect.arrayContaining([expect.stringMatching(/^telegram-artifact:/u), "telegram-message:71"]))
    const artifactRoot = path.join(f.agentRoot, "state", "telegram", "effects")
    const artifact = JSON.parse(fs.readFileSync(path.join(artifactRoot, fs.readdirSync(artifactRoot)[0]!), "utf8"))
    expect(artifact.parts[0]).toMatchObject({ state: "session_recorded", messageId: 71, sessionEventId: "evt-000002" })

    await f.getOnMessage()({ updateId: 1518, messageId: "1519", userId: "42", chatId: "42", text: "What did you mean?", replyToMessageId: "71" })
    expect(f.runTurn.mock.calls[0]![0].ingressRelations.replyToEventId).toBe("evt-000002")
  })
})
