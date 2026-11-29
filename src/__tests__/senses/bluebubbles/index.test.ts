import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"

vi.mock("../../../mind/session-transaction", () => ({
  withSessionTurnLease: async (sessionPath: string, work: (lease: any) => Promise<any>) => work({
    sessionPath,
    ownerId: "bluebubbles-test-owner",
    ownerToken: "bluebubbles-test-token",
    release: async () => undefined,
  }),
}))
import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { createHash } from "node:crypto"
import { Readable } from "node:stream"
import { currentTestObservedNervesEvent } from "../../helpers/current-test-nerves"
import { openTurnAttempts } from "../../../senses/turn-attempts"
import { readBlueBubblesOutboundRecord } from "../../../senses/bluebubbles/outbound-state"

// The server-account check has its own tests (host-account-verifier.test.ts);
// here every server runs under the agent's declared host account unless a test says otherwise.
const hostAccount = vi.hoisted(() => ({ verify: vi.fn(async (_input: unknown) => undefined) }))
vi.mock("../../../senses/bluebubbles/host-account-verifier", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../../senses/bluebubbles/host-account-verifier")>()),
  verifyBlueBubblesServerAccount: (input: unknown) => hostAccount.verify(input),
}))

const outbound = vi.hoisted(() => ({ record: vi.fn((_input: unknown) => "recorded"), drain: vi.fn((..._args: unknown[]) => 0) }))
vi.mock("../../../mind/outbound-record", async (original) => ({
  ...await original<typeof import("../../../mind/outbound-record")>(),
  recordOutboundInSession: (input: unknown) => outbound.record(input),
  drainOutboundRecords: (...args: unknown[]) => outbound.drain(...args),
}))

const mocks = vi.hoisted(() => ({
  runAgent: vi.fn(),
  buildSystem: vi.fn().mockResolvedValue({ stable: "system prompt", volatile: "" }),
  createSummarize: vi.fn(() => vi.fn()),
  sessionPath: vi.fn().mockReturnValue("/tmp/bluebubbles-session.json"),
  getBlueBubblesConfig: vi.fn().mockReturnValue({
    serverUrl: "http://bluebubbles.local",
    password: "secret-token",
    accountId: "default",
    ownHandles: [],
  }),
  getBlueBubblesChannelConfig: vi.fn().mockReturnValue({
    port: 18790,
    webhookPath: "/bluebubbles-webhook",
    requestTimeoutMs: 30000,
  }),
  getAgentName: vi.fn().mockReturnValue("testagent"),
  getAgentRoot: vi.fn().mockReturnValue("/mock/agent/root"),
  loadSession: vi.fn().mockReturnValue(null),
  saveSession: vi.fn(),
  postTurnTrim: vi.fn().mockReturnValue({ currentMessages: [], trimmedMessages: [], currentIngressTimes: [], maxTokens: 128000, contextMargin: 0 }),
  postTurnPersist: vi.fn().mockReturnValue([]),
  deferPostTurnPersist: vi.fn().mockResolvedValue([]),
  accumulateFriendTokens: vi.fn(),
  resolveContext: vi.fn(),
  resolverCtor: vi.fn(),
  storeCtor: vi.fn(),
  emitNervesEvent: vi.fn(),
  sendText: vi.fn().mockResolvedValue({ messageGuid: "sent-guid" }),
  sendTextBeforeTransport: vi.fn(),
  editMessage: vi.fn().mockResolvedValue(undefined),
  setTyping: vi.fn().mockResolvedValue(undefined),
  markChatRead: vi.fn().mockResolvedValue(undefined),
  checkHealth: vi.fn().mockResolvedValue(undefined),
  listRecentMessages: vi.fn().mockResolvedValue([]),
  listArrivalsAfter: vi.fn().mockResolvedValue([]),
  queryRecentMessagesWithMetadata: vi.fn(),
  repairEvent: vi.fn(async (event: unknown) => event),
  getMessageText: vi.fn(async () => null),
  getRepliedMessage: undefined as undefined | ((guid: string) => Promise<unknown>),
  recordMutation: vi.fn(),
  initializeSemanticCutover: vi.fn(),
  writeSemanticCapture: vi.fn(),
  acquireSemanticClaim: vi.fn(),
  releaseSemanticClaim: vi.fn(),
  writeSemanticHandled: vi.fn(),
  allocateSemanticCoordinate: vi.fn(),
  listPendingSemanticCaptures: vi.fn(),
  semanticCaptures: new Map<string, any>(),
  semanticHandled: new Map<string, any>(),
  semanticClaims: new Map<string, { lease: any; released: Promise<void>; resolve: () => void }>(),
  createServer: vi.fn(),
  listen: vi.fn((...args: unknown[]) => (args.find((arg) => typeof arg === "function") as (() => void) | undefined)?.()),
  handleInboundTurn: vi.fn(),
  getChannelCapabilities: vi.fn(),
  getPendingDir: vi.fn(),
  drainPending: vi.fn(),
  drainDeferredReturns: vi.fn(),
  enforceTrustGate: vi.fn(),
  findByExternalId: vi.fn().mockResolvedValue(null),
  listAll: vi.fn().mockResolvedValue([]),
  recoverRuntimeCwd: vi.fn(() => "/repo/root"),
  createWebhookReconciler: vi.fn(() => ({ reconcileNow: vi.fn(), close: vi.fn() })),
  webhookReconcilerClose: vi.fn(),
  loadMachineIdentity: vi.fn(() => ({ machineId: "machine_test" })),
  lastStoreInstance: null as any,
}))

const tempDirs: string[] = []

function makeTempDir(): string {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "bb-runtime-cleanup-"))
  tempDirs.push(dir)
  return dir
}

function createDeferred<T = void>(): {
  promise: Promise<T>
  resolve: (value: T | PromiseLike<T>) => void
  reject: (reason?: unknown) => void
} {
  let resolve!: (value: T | PromiseLike<T>) => void
  let reject!: (reason?: unknown) => void
  const promise = new Promise<T>((res, rej) => {
    resolve = res
    reject = rej
  })
  return { promise, resolve, reject }
}

function rejectWhenTurnAborts(input: { signal?: AbortSignal }): Promise<never> {
  return new Promise((_resolve, reject) => {
    const rejectAbort = () => reject(input.signal?.reason ?? new DOMException("aborted", "AbortError"))
    if (input.signal?.aborted) rejectAbort()
    else input.signal?.addEventListener("abort", rejectAbort, { once: true })
  })
}

async function flushAsyncWork(): Promise<void> {
  for (let tick = 0; tick < 8; tick++) await Promise.resolve()
}

async function waitFor(predicate: () => boolean, attempts = 400): Promise<void> {
  for (let index = 0; index < attempts; index++) {
    if (predicate()) return
    await new Promise((resolve) => setTimeout(resolve, 0))
  }
  throw new Error("timed out waiting for predicate")
}

function createClosableServer(): { server: any; close: () => void } {
  let closeHandler: (() => void) | undefined
  const server = {
    listen: vi.fn((...args: unknown[]) => (args.find((arg) => typeof arg === "function") as (() => void) | undefined)?.()),
    on: vi.fn((event: string, cb: () => void) => {
      if (event === "close") closeHandler = cb
      return server
    }),
    close: vi.fn(),
    closeAllConnections: vi.fn(),
  }

  return {
    server,
    close: () => closeHandler?.(),
  }
}

function writeFile(filePath: string): void {
  fs.mkdirSync(path.dirname(filePath), { recursive: true })
  fs.writeFileSync(filePath, "{}")
}

function sha256Hex(input: string): string {
  return createHash("sha256").update(input).digest("hex")
}

vi.mock("../../../heart/core", () => ({
  runAgent: (...args: any[]) => mocks.runAgent(...args),
  createSummarize: () => mocks.createSummarize(),
}))

// Hard-mock the daemon socket client. The runtime guard in socket-client.ts
// already prevents real socket calls under vitest (by detecting process.argv),
// but the explicit mock lets tests that care assert on call counts and avoids
// the per-file allowlist in test-isolation.contract.test.ts.
vi.mock("../../../heart/daemon/socket-client", () => ({
  DEFAULT_DAEMON_SOCKET_PATH: "/tmp/ouroboros-test-mock.sock",
  sendDaemonCommand: vi.fn().mockResolvedValue({ ok: true }),
  checkDaemonSocketAlive: vi.fn().mockResolvedValue(false),
  requestInnerWake: vi.fn().mockResolvedValue(null),
}))

vi.mock("../../../mind/prompt", () => ({
  buildSystem: (...args: any[]) => mocks.buildSystem(...args),
  flattenSystemPrompt: (sp: any) => [sp?.stable, sp?.volatile].filter(Boolean).join("\n\n"),
}))

vi.mock("../../../heart/config", () => ({
  sessionPath: (...args: any[]) => mocks.sessionPath(...args),
  getBlueBubblesConfig: (...args: any[]) => mocks.getBlueBubblesConfig(...args),
  getBlueBubblesChannelConfig: (...args: any[]) => mocks.getBlueBubblesChannelConfig(...args),
  sanitizeKey: (value: string) => value.replace(/[^a-zA-Z0-9;+.-]+/g, "_"),
}))

vi.mock("../../../heart/machine-identity", () => ({
  loadOrCreateMachineIdentity: (...args: any[]) => mocks.loadMachineIdentity(...args),
}))

vi.mock("../../../senses/bluebubbles/webhook-registration", () => ({
  createBlueBubblesWebhookReconciler: (...args: any[]) => {
    const reconciler = mocks.createWebhookReconciler(...args)
    reconciler.close = mocks.webhookReconcilerClose
    return reconciler
  },
}))

vi.mock("../../../mind/context", () => ({
  loadSession: (...args: any[]) => mocks.loadSession(...args),
  saveSession: (...args: any[]) => mocks.saveSession(...args),
  postTurnTrim: (...args: any[]) => mocks.postTurnTrim(...args),
  postTurnPersist: (...args: any[]) => mocks.postTurnPersist(...args),
  deferPostTurnPersist: (...args: any[]) => mocks.deferPostTurnPersist(...args),
  deleteSession: vi.fn(),
}))

// Friends now lives in the @ouro.bot/friends package (a single barrel module).
// The previously separate tokens/store-file/resolver/channel mocks merge into one
// package mock that spreads the real barrel and overrides the four used symbols.
vi.mock("@ouro.bot/friends", async () => {
  const actual = await vi.importActual<typeof import("@ouro.bot/friends")>("@ouro.bot/friends")
  return {
    ...actual,
    accumulateFriendTokens: (...args: any[]) => mocks.accumulateFriendTokens(...args),
    getChannelCapabilities: (...args: any[]) => mocks.getChannelCapabilities(...args),
    FileFriendStore: vi.fn(function (this: any, root: string) {
      mocks.storeCtor(root)
      mocks.lastStoreInstance = this
      this.get = vi.fn()
      this.put = vi.fn()
      this.delete = vi.fn()
      this.findByExternalId = (...args: any[]) => mocks.findByExternalId(...args)
      this.hasAnyFriends = vi.fn().mockResolvedValue(true)
      Object.defineProperty(this, "listAll", {
        get: () => mocks.listAll ? (...args: any[]) => mocks.listAll(...args) : undefined,
        configurable: true,
      })
    }),
    FriendResolver: vi.fn(function (this: any, store: unknown, params: unknown) {
      mocks.resolverCtor(store, params)
      this.resolve = (...args: any[]) => mocks.resolveContext(...args)
    }),
  }
})

vi.mock("../../../heart/identity", () => ({
  getAgentName: mocks.getAgentName,
  getAgentRoot: mocks.getAgentRoot,
  resetAgentConfigCache: vi.fn(),
  loadAgentConfig: vi.fn(() => ({
    name: "testagent",
    provider: "minimax",
    phrases: {
      thinking: ["thinking"],
      tool: ["tool"],
      followup: ["followup"],
    },
  })),
}))

vi.mock("../../../heart/runtime-cwd", () => ({
  recoverRuntimeCwd: (...args: any[]) => mocks.recoverRuntimeCwd(...args),
}))

vi.mock("../../../nerves/runtime", async () => {
  const actual = await vi.importActual<typeof import("../../../nerves/runtime")>("../../../nerves/runtime")
  return {
    ...actual,
    emitNervesEvent: (event: Parameters<typeof actual.emitNervesEvent>[0]) => {
      mocks.emitNervesEvent(event)
      return actual.emitNervesEvent(event)
    },
  }
})

vi.mock("../../../senses/bluebubbles/client", async () => {
  const actual = await vi.importActual<typeof import("../../../senses/bluebubbles/client")>(
    "../../../senses/bluebubbles/client",
  )
  return {
    ...actual,
    createBlueBubblesClient: vi.fn(() => ({
      sendText: (...args: any[]) => {
        const beforeTransport = mocks.sendTextBeforeTransport(...args)
        if (beforeTransport) return beforeTransport
        if (args[0]?.beforeTransportInvocation?.() === false) {
          return Promise.reject(new actual.BlueBubblesSendError({
            message: "BlueBubbles send was not admitted at the transport boundary.",
            httpStatus: null,
            errorCode: "admission_denied",
            transportInvoked: false,
          }))
        }
        args[0]?.onTransportInvocation?.()
        return mocks.sendText(...args)
      },
      editMessage: (...args: any[]) => mocks.editMessage(...args),
      setTyping: (...args: any[]) => mocks.setTyping(...args),
      markChatRead: (...args: any[]) => mocks.markChatRead(...args),
      checkHealth: (...args: any[]) => mocks.checkHealth(...args),
      listRecentMessages: (...args: any[]) => mocks.listRecentMessages(...args),
      listArrivalsAfter: (...args: any[]) => mocks.listArrivalsAfter(...args),
      queryRecentMessagesWithMetadata: (...args: any[]) => mocks.queryRecentMessagesWithMetadata(...args),
      repairEvent: (...args: any[]) => mocks.repairEvent(...args),
      getMessageText: (...args: any[]) => mocks.getMessageText(...args),
      ...(mocks.getRepliedMessage ? { getRepliedMessage: (guid: string) => mocks.getRepliedMessage!(guid) } : {}),
    })),
  }
})

vi.mock("../../../senses/bluebubbles/semantic-receipts", async () => {
  const actual = await vi.importActual<typeof import("../../../senses/bluebubbles/semantic-receipts")>(
    "../../../senses/bluebubbles/semantic-receipts",
  )
  return {
    ...actual,
    initializeBlueBubblesSemanticCutover: (...args: any[]) => mocks.initializeSemanticCutover(...args),
    writeBlueBubblesSemanticCapture: (...args: any[]) => mocks.writeSemanticCapture(...args),
    acquireBlueBubblesSemanticClaim: (...args: any[]) => mocks.acquireSemanticClaim(...args),
    releaseBlueBubblesSemanticClaim: (...args: any[]) => mocks.releaseSemanticClaim(...args),
    writeBlueBubblesSemanticHandled: (...args: any[]) => mocks.writeSemanticHandled(...args),
    allocateBlueBubblesReactionCoordinate: (...args: any[]) => mocks.allocateSemanticCoordinate(...args),
    listPendingBlueBubblesSemanticCaptures: (...args: any[]) => mocks.listPendingSemanticCaptures(...args),
  }
})

vi.mock("node:http", () => ({
  createServer: (...args: any[]) => mocks.createServer(...args),
}))

vi.mock("../../../senses/pipeline", () => ({
  handleInboundTurn: (...args: any[]) => mocks.handleInboundTurn(...args),
}))

vi.mock("../../../mind/pending", async () => {
  // The agent's own private-runtime notes are real files under each test's agent root.
  const actual = await vi.importActual<typeof import("../../../mind/pending")>("../../../mind/pending")
  return {
    getPendingDir: (...args: any[]) => mocks.getPendingDir(...args),
    drainPending: (...args: any[]) => mocks.drainPending(...args),
    drainDeferredReturns: (...args: any[]) => mocks.drainDeferredReturns(...args),
    claimHeldNotices: actual.claimHeldNotices,
    getPrivateRuntimePendingDir: actual.getPrivateRuntimePendingDir,
    queuePendingMessageOnce: actual.queuePendingMessageOnce,
  }
})

vi.mock("../../../senses/trust-gate", () => ({
  enforceTrustGate: (...args: any[]) => mocks.enforceTrustGate(...args),
}))

const dmThreadPayload = {
  type: "new-message",
  data: {
    guid: "C4B2E437-A373-43F6-9740-9CD84E5893A0",
    text: "threaded reply",
    handle: {
      address: "owner@example.test",
      service: "iMessage",
    },
    attachments: [],
    dateCreated: 1772946888623,
    isFromMe: false,
    threadOriginatorGuid: "54D4109C-7170-41A1-8161-F6F8C863CC0D",
    chats: [
      {
        guid: "any;-;owner@example.test",
        style: 45,
        chatIdentifier: "owner@example.test",
        displayName: "",
      },
    ],
  },
}

const dmTopLevelPayload = {
  type: "new-message",
  data: {
    guid: "B20D4E2B-2E6E-48B5-95CD-6E24A368E4A7",
    text: "top-level follow-up",
    handle: {
      address: "owner@example.test",
      service: "iMessage",
    },
    attachments: [],
    dateCreated: 1772946889999,
    isFromMe: false,
    threadOriginatorGuid: null,
    chats: [
      {
        guid: "any;-;owner@example.test",
        style: 45,
        chatIdentifier: "owner@example.test",
        displayName: "",
      },
    ],
  },
}

const groupThreadPayload = {
  type: "new-message",
  data: {
    guid: "E29915DA-FC59-412A-BACC-B5EEDBA414EB",
    text: "yay!",
    handle: {
      address: "owner@example.test",
      service: "iMessage",
    },
    attachments: [],
    dateCreated: 1772947679927,
    isFromMe: false,
    threadOriginatorGuid: "3E02B90F-D374-4381-BDD2-3572D3EB1195",
    chats: [
      {
        guid: "any;+;35820e69c97c459992d29a334f412979",
        style: 43,
        chatIdentifier: "35820e69c97c459992d29a334f412979",
        displayName: "Consciousness TBD",
      },
    ],
  },
}

const reactionPayload = {
  type: "new-message",
  data: {
    guid: "BA2CFB68-52D2-4D8F-8A33-394C37035347",
    text: "Loved “great”",
    handle: {
      address: "owner@example.test",
      service: "iMessage",
    },
    attachments: [],
    dateCreated: 1772948058386,
    isFromMe: false,
    associatedMessageGuid: "p:0/CB4EB152-A678-4F0E-8075-1AB09B5496F8",
    associatedMessageType: "love",
    chats: [
      {
        guid: "any;-;owner@example.test",
        style: 45,
        chatIdentifier: "owner@example.test",
        displayName: "",
      },
    ],
  },
}

const readPayload = {
  type: "updated-message",
  data: {
    guid: "174D57C8-5985-4528-8539-E4DBD777FE59",
    text: "still here",
    handle: {
      address: "owner@example.test",
      service: "iMessage",
    },
    attachments: [],
    dateCreated: 1772948413321,
    dateRead: 1772948415000,
    isFromMe: false,
    chats: [
      {
        guid: "any;-;owner@example.test",
        style: 45,
        chatIdentifier: "owner@example.test",
        displayName: "",
      },
    ],
  },
}

const editPayload = {
  type: "updated-message",
  data: {
    guid: "4A4F2A85-21AD-4AC6-98A8-34B8F4D07AA9",
    text: "edited version",
    handle: {
      address: "owner@example.test",
      service: "iMessage",
    },
    attachments: [],
    dateCreated: 1772949000000,
    dateEdited: 1772949005000,
    isFromMe: false,
    chats: [
      {
        guid: "any;-;owner@example.test",
        style: 45,
        chatIdentifier: "owner@example.test",
        displayName: "",
      },
    ],
  },
}

const unsendPayload = {
  type: "updated-message",
  data: {
    guid: "A9C0AB3C-858A-42BC-9951-66A5C9B1B2B8",
    text: "",
    handle: {
      address: "owner@example.test",
      service: "iMessage",
    },
    attachments: [],
    dateCreated: 1772949100000,
    dateRetracted: 1772949105000,
    isFromMe: false,
    chats: [
      {
        guid: "any;-;owner@example.test",
        style: 45,
        chatIdentifier: "owner@example.test",
        displayName: "",
      },
    ],
  },
}

const deliveryPayload = {
  type: "updated-message",
  data: {
    guid: "D4CF9CC0-C1B5-4CF0-9397-E29FE23BAE51",
    text: "delivered",
    handle: {
      address: "owner@example.test",
      service: "iMessage",
    },
    attachments: [],
    dateCreated: 1772949150000,
    isDelivered: true,
    isFromMe: false,
    chats: [
      {
        guid: "any;-;owner@example.test",
        style: 45,
        chatIdentifier: "owner@example.test",
        displayName: "",
      },
    ],
  },
}

const fromMePayload = {
  ...dmThreadPayload,
  data: {
    ...dmThreadPayload.data,
    guid: "EAC6F0AD-2869-4D99-B6F4-10D6D8A03C4A",
    isFromMe: true,
  },
}

/** BlueBubbles' arrival query over an in-memory Messages table: ROWID bounds, newest sent time first. */
function fakeArrivalDatabase(initial: Array<{ rowId: number; sentAt: number; fromMe: boolean }>) {
  const rows = [...initial]
  const failures: unknown[] = []
  mocks.listArrivalsAfter.mockImplementation(async (params: { afterRowId?: number; throughRowId?: number; limit: number; offset: number }) => {
    if (failures.length > 0) throw failures.shift()
    return rows
      .filter((row) => (params.afterRowId === undefined || row.rowId > params.afterRowId)
        && (params.throughRowId === undefined || row.rowId <= params.throughRowId))
      .sort((left, right) => right.sentAt - left.sentAt)
      .slice(params.offset, params.offset + params.limit)
  })
  return {
    add: (row: { rowId: number; sentAt: number; fromMe: boolean }) => { rows.push(row) },
    failNext: (error: unknown) => { failures.push(error) },
  }
}

function makeCatchUpMessage(overrides: Partial<{
  messageGuid: string
  timestamp: number
  fromMe: boolean | null
  text: string
  textForAgent: string
}> = {}) {
  const text = overrides.text ?? overrides.textForAgent ?? "missed while bluebubbles was offline"
  return {
    kind: "message" as const,
    eventType: "new-message",
    messageGuid: overrides.messageGuid ?? "catchup-guid",
    timestamp: overrides.timestamp ?? Date.now(),
    fromMe: Object.prototype.hasOwnProperty.call(overrides, "fromMe")
      ? overrides.fromMe ?? null
      : false,
    sender: {
      provider: "imessage-handle" as const,
      externalId: "owner@example.test",
      rawId: "owner@example.test",
      displayName: "owner@example.test",
      observed: true,
    },
    chat: {
      chatGuid: "any;-;owner@example.test",
      chatIdentifier: "owner@example.test",
      isGroup: false,
      sessionKey: "chat:any;-;owner@example.test",
      sendTarget: { kind: "chat_guid" as const, value: "any;-;owner@example.test" },
      participantHandles: [],
    },
    text,
    textForAgent: overrides.textForAgent ?? text,
    attachments: [],
    hasPayloadData: false,
    requiresRepair: false,
  }
}

const groupReactionPayload = {
  ...reactionPayload,
  data: {
    ...reactionPayload.data,
    chats: [
      {
        guid: "any;+;35820e69c97c459992d29a334f412979",
        style: 43,
        chatIdentifier: "35820e69c97c459992d29a334f412979",
        displayName: "Consciousness TBD",
      },
    ],
  },
}

const identifierOnlyPayload = {
  type: "new-message",
  data: {
    guid: "E5F304D7-12E2-42FD-8E15-8130BDA37C80",
    text: "identifier only",
    handle: {
      id: "+1 (973) 508-0289",
    },
    attachments: [],
    isFromMe: false,
    chats: [
      {
        identifier: "+1 (973) 508-0289",
      },
    ],
  },
}

const identifierBindingPayload = {
  ...identifierOnlyPayload,
  data: {
    ...identifierOnlyPayload.data,
    guid: "IDENTIFIER-BINDING-MESSAGE",
    text: "bind identifier to guid",
    chats: [{
      guid: "any;-;identifier-bound-chat",
      identifier: "+1 (973) 508-0289",
    }],
  },
}

const groupWithParticipantsPayload = {
  type: "new-message",
  data: {
    guid: "F39A15DA-FC59-412A-BACC-B5EEDBA414EB",
    text: "hello from group",
    handle: {
      address: "acquaintance@example.com",
      service: "iMessage",
    },
    attachments: [],
    dateCreated: 1772947700000,
    isFromMe: false,
    chats: [
      {
        guid: "any;+;groupchat123",
        style: 43,
        chatIdentifier: "groupchat123",
        displayName: "Family Group",
        participants: [
          { address: "acquaintance@example.com" },
          { address: "familymember@example.com" },
          { address: "other@example.com" },
        ],
      },
    ],
  },
}

const groupOrientationPayload = {
  type: "new-message",
  data: {
    guid: "SYNTHETIC-GROUP-ORIENTATION-MESSAGE",
    text: "please end the report",
    handle: {
      address: "ari@example.test",
      service: "iMessage",
    },
    attachments: [],
    dateCreated: 1772947800000,
    isFromMe: false,
    chats: [
      {
        guid: "any;+;synthetic-orientation-group",
        style: 43,
        chatIdentifier: "synthetic-orientation-group",
        displayName: "Synthetic Orientation Group",
        participants: [
          { address: "ari@example.test" },
          { address: "sam@example.test" },
        ],
      },
    ],
  },
}

async function makeStoredSemanticCapture(
  payload: unknown = dmTopLevelPayload,
  options: {
    capturedAt?: string
    targetAuthorship?: "agent" | "non_agent_unknown" | null
  } = {},
) {
  const { normalizeBlueBubblesEvent } = await import("../../../senses/bluebubbles/model")
  const { buildBlueBubblesSemanticCapture } = await import("../../../senses/bluebubbles/semantic-receipts")
  const normalized = normalizeBlueBubblesEvent(payload)
  const capture = buildBlueBubblesSemanticCapture({
    cutover: {
      schemaVersion: 1,
      providerNamespace: "11111111-1111-4111-8111-111111111111",
      effectiveAt: "2026-07-30T00:00:00.000Z",
    },
    capturedAt: options.capturedAt ?? "2026-07-30T18:00:00.000Z",
    event: normalized,
    targetAuthorship: options.targetAuthorship ?? null,
    coordinateGeneration: normalized.kind === "mutation" && normalized.mutationType === "reaction"
      ? 0
      : undefined,
  })
  expect(capture).not.toBeNull()
  return capture!
}

async function queueStoredSemanticCapture(
  payload: unknown = dmTopLevelPayload,
  options: {
    capturedAt?: string
    targetAuthorship?: "agent" | "non_agent_unknown" | null
  } = {},
) {
  const capture = await makeStoredSemanticCapture(payload, options)
  mocks.semanticCaptures.set(capture.keyHash, capture)
  return capture
}

async function makeStoredSemanticCaptureFromEvent(
  event: ReturnType<typeof makeCatchUpMessage>,
  options: { capturedAt?: string } = {},
) {
  const { buildBlueBubblesSemanticCapture } = await import("../../../senses/bluebubbles/semantic-receipts")
  const capture = buildBlueBubblesSemanticCapture({
    cutover: {
      schemaVersion: 1,
      providerNamespace: "11111111-1111-4111-8111-111111111111",
      effectiveAt: "2026-07-30T00:00:00.000Z",
    },
    capturedAt: options.capturedAt ?? "2026-07-30T18:00:00.000Z",
    event: {
      ...event,
      sender: { ...event.sender, observed: true },
    },
    targetAuthorship: null,
  })
  expect(capture).not.toBeNull()
  return capture!
}

async function queueStoredSemanticCaptureFromEvent(
  event: ReturnType<typeof makeCatchUpMessage>,
  options: { capturedAt?: string } = {},
) {
  const capture = await makeStoredSemanticCaptureFromEvent(event, options)
  mocks.semanticCaptures.set(capture.keyHash, capture)
  return capture
}

const defaultFriendContext = {
  friend: {
    id: "friend-uuid",
    name: "Ari",
    externalIds: [],
    tenantMemberships: [],
    toolPreferences: {},
    notes: {},
    createdAt: "2026-01-01",
    updatedAt: "2026-01-01",
    schemaVersion: 1,
  },
  channel: {
    channel: "bluebubbles",
    senseType: "open",
    availableIntegrations: [],
    supportsMarkdown: false,
    supportsStreaming: false,
    supportsRichCards: false,
    maxMessageLength: Infinity,
  },
}

function resetMocks(): void {
  mocks.runAgent.mockReset().mockImplementation(async (_messages: any, callbacks: any) => {
    callbacks.onModelStart()
    callbacks.onTextChunk("got it")
    return {
      outcome: "settled",
      completion: { answer: "got it", intent: "complete" },
      usage: {
        input_tokens: 10,
        output_tokens: 5,
        reasoning_tokens: 0,
        total_tokens: 15,
      },
    }
  })
  mocks.buildSystem.mockReset().mockResolvedValue({ stable: "system prompt", volatile: "" })
  mocks.sessionPath.mockReset().mockReturnValue("/tmp/bluebubbles-session.json")
  mocks.getBlueBubblesConfig.mockReset().mockReturnValue({
    serverUrl: "http://bluebubbles.local",
    password: "secret-token",
    accountId: "default",
    ownHandles: [],
  })
  mocks.getBlueBubblesChannelConfig.mockReset().mockReturnValue({
    port: 18790,
    webhookPath: "/bluebubbles-webhook",
    requestTimeoutMs: 30000,
  })
  mocks.getAgentName.mockReset().mockReturnValue("testagent")
  mocks.getAgentRoot.mockReset().mockReturnValue(makeTempDir())
  mocks.loadSession.mockReset().mockReturnValue(null)
  mocks.saveSession.mockReset()
  mocks.postTurnTrim.mockReset().mockReturnValue({ currentMessages: [], trimmedMessages: [], currentIngressTimes: [], maxTokens: 128000, contextMargin: 0 })
  mocks.postTurnPersist.mockReset().mockReturnValue([])
  mocks.deferPostTurnPersist.mockReset().mockResolvedValue([])
  mocks.accumulateFriendTokens.mockReset()
  mocks.resolveContext.mockReset().mockResolvedValue(defaultFriendContext)
  mocks.getChannelCapabilities.mockReset().mockReturnValue({
    channel: "bluebubbles",
    senseType: "open",
    availableIntegrations: [],
    supportsMarkdown: false,
    supportsStreaming: false,
    supportsRichCards: false,
    maxMessageLength: Infinity,
  })
  mocks.getPendingDir.mockReset().mockReturnValue("/tmp/pending/friend-uuid/bluebubbles/session")
  mocks.drainPending.mockReset().mockReturnValue([])
  mocks.drainDeferredReturns.mockReset().mockReturnValue([])
  mocks.enforceTrustGate.mockReset().mockReturnValue({ allowed: true })
  mocks.findByExternalId.mockReset().mockResolvedValue(null)
  mocks.listAll.mockReset().mockResolvedValue([])
  mocks.recoverRuntimeCwd.mockReset().mockReturnValue("/repo/root")
  mocks.createWebhookReconciler.mockReset().mockReturnValue({ reconcileNow: vi.fn(), close: mocks.webhookReconcilerClose })
  mocks.webhookReconcilerClose.mockReset()
  mocks.loadMachineIdentity.mockReset().mockReturnValue({ machineId: "machine_test" })
  mocks.lastStoreInstance = null
  // handleInboundTurn: by default, simulate a successful pipeline run that calls
  // the injected runAgent (which triggers BB callbacks for text buffering/flush).
  // Mirrors the real pipeline: resolves friend, builds toolContext with context/friendStore,
  // calls injected runAgent, postTurn, and accumulateFriendTokens.
  mocks.handleInboundTurn.mockReset().mockImplementation(async (input: any) => {
    const resolvedContext = await input.friendResolver.resolve()
    const sessionMessages = await input.sessionLoader.loadOrCreate()
    const msgs = sessionMessages.messages
    for (const m of input.messages) msgs.push(m)
    // Mirror pipeline: merge context and friendStore into runAgentOptions.toolContext
    const existingToolContext = input.runAgentOptions?.toolContext
    let pipelineOpts = {
      ...input.runAgentOptions,
      toolContext: {
        signin: async () => undefined,
        ...existingToolContext,
        context: resolvedContext,
        friendStore: input.friendStore,
      },
    }
    const preparedOptions = await input.prepareRunAgentOptions?.({
      messages: msgs,
      currentUserMessages: input.messages,
      resolvedContext,
      runAgentOptions: pipelineOpts,
    })
    if (preparedOptions) {
      pipelineOpts = {
        ...pipelineOpts,
        ...preparedOptions,
        toolContext: {
          ...pipelineOpts.toolContext,
          ...preparedOptions.toolContext,
        },
      }
    }
    const result = await input.runAgent(msgs, input.callbacks, input.channel, input.signal, pipelineOpts)
    input.postTurn(msgs, sessionMessages.sessionPath, result.usage)
    await input.accumulateFriendTokens(input.friendStore, resolvedContext.friend.id, result.usage)
    return {
      resolvedContext,
      gateResult: { allowed: true },
      usage: result.usage,
      sessionPath: sessionMessages.sessionPath,
      messages: msgs,
    }
  })
  mocks.resolverCtor.mockReset()
  mocks.storeCtor.mockReset()
  mocks.emitNervesEvent.mockReset()
  mocks.sendText.mockReset().mockResolvedValue({ messageGuid: "sent-guid" })
  mocks.sendTextBeforeTransport.mockReset()
  mocks.editMessage.mockReset().mockResolvedValue(undefined)
  mocks.setTyping.mockReset().mockResolvedValue(undefined)
  mocks.markChatRead.mockReset().mockResolvedValue(undefined)
  mocks.checkHealth.mockReset().mockResolvedValue(undefined)
  mocks.listRecentMessages.mockReset().mockResolvedValue([])
  mocks.listArrivalsAfter.mockReset().mockResolvedValue([])
  mocks.queryRecentMessagesWithMetadata.mockReset().mockImplementation(async (params: any = {}) => {
    const messages = await mocks.listRecentMessages(params)
    return {
      messages,
      rawRowCount: messages.length,
      normalizedRowCount: messages.length,
      skippedRowCount: 0,
      invalidCausalTimestampRowCount: 0,
      request: {
        limit: Math.max(1, Math.min(100, Math.floor(params.limit ?? 50))),
        offset: Math.max(0, Math.floor(params.offset ?? 0)),
        sort: "DESC",
        ...(params.chatGuid?.trim() ? { chatGuid: params.chatGuid.trim() } : {}),
        ...(params.chatIdentifier?.trim() ? { chatIdentifier: params.chatIdentifier.trim() } : {}),
        ...(typeof params.beforeTimestamp === "number" && Number.isFinite(params.beforeTimestamp)
          ? { beforeTimestamp: params.beforeTimestamp }
          : {}),
      },
    }
  })
  mocks.repairEvent.mockReset().mockImplementation(async (event: unknown) => event)
  mocks.getMessageText.mockReset().mockResolvedValue(null)
  mocks.getRepliedMessage = undefined
  mocks.recordMutation.mockReset()
  mocks.initializeSemanticCutover.mockReset().mockReturnValue({
    schemaVersion: 1,
    providerNamespace: "11111111-1111-4111-8111-111111111111",
    effectiveAt: "2026-07-30T00:00:00.000Z",
  })
  mocks.semanticCaptures.clear()
  mocks.semanticHandled.clear()
  mocks.semanticClaims.clear()
  mocks.writeSemanticCapture.mockReset().mockImplementation((_agentName: string, capture: any) => {
    if (mocks.semanticCaptures.has(capture.keyHash)) return "semantic_capture_duplicate"
    mocks.semanticCaptures.set(capture.keyHash, capture)
    return "semantic_capture_published"
  })
  mocks.acquireSemanticClaim.mockReset().mockImplementation(async (
    _agentName: string,
    identity: { canonicalKey: string; keyHash: string },
  ) => {
    const inFlight = mocks.semanticClaims.get(identity.keyHash)
    if (inFlight) await inFlight.released
    const handled = mocks.semanticHandled.get(identity.keyHash)
    if (handled) return { status: "already_handled", record: handled }
    const lease = {
      status: "acquired",
      record: {
        schemaVersion: 1,
        canonicalKey: identity.canonicalKey,
        keyHash: identity.keyHash,
        owner: {
          operationId: `semantic-handle:${identity.keyHash}`,
          pid: 4242,
          bootIdentity: "test-boot",
          processStartedAt: "test-process",
          acquiredAt: "2026-07-30T18:00:00.000Z",
        },
      },
    }
    let resolve!: () => void
    const released = new Promise<void>((done) => {
      resolve = done
    })
    mocks.semanticClaims.set(identity.keyHash, { lease, released, resolve })
    return lease
  })
  mocks.releaseSemanticClaim.mockReset().mockImplementation((_agentName: string, lease: any) => {
    const keyHash = lease?.record?.keyHash
    const claim = mocks.semanticClaims.get(keyHash)
    if (!claim || claim.lease !== lease) return false
    mocks.semanticClaims.delete(keyHash)
    claim.resolve()
    return true
  })
  mocks.writeSemanticHandled.mockReset().mockImplementation((_agentName: string, record: any) => {
    if (mocks.semanticHandled.has(record.keyHash)) return "semantic_handled_duplicate"
    mocks.semanticHandled.set(record.keyHash, record)
    return "semantic_handled_published"
  })
  mocks.allocateSemanticCoordinate.mockReset().mockImplementation(async (
    _agentName: string,
    input: { coordinateKey: string; coordinateHash: string; canonicalAction: "add" | "remove" },
  ) => ({
    schemaVersion: 1,
    coordinateKey: input.coordinateKey,
    coordinateHash: input.coordinateHash,
    generation: 0,
    lastAction: input.canonicalAction,
    updatedAt: "2026-07-30T18:00:00.000Z",
  }))
  mocks.listPendingSemanticCaptures.mockReset().mockImplementation(() => (
    [...mocks.semanticCaptures.values()].filter((capture) => !mocks.semanticHandled.has(capture.keyHash))
  ))
  mocks.listen.mockReset().mockImplementation((...args: unknown[]) => (args.find((arg) => typeof arg === "function") as (() => void) | undefined)?.())
  mocks.createServer.mockReset().mockImplementation((handler: unknown) => ({
    listen: mocks.listen,
    close: vi.fn(),
    handler,
  }))
}

function firstRunAgentMessages(): any[] {
  return mocks.runAgent.mock.calls[0]?.[0] ?? []
}

function firstRunAgentOptions(): any {
  return mocks.runAgent.mock.calls[0]?.[4]
}

function lastUserMessageContent(): unknown {
  const messages = firstRunAgentMessages()
  return [...messages].reverse().find((message) => message.role === "user")?.content
}

function createMockRequest(method: string, url: string, body?: unknown): Readable & {
  method: string
  url: string
  headers: Record<string, string>
} {
  const payload = typeof body === "undefined"
    ? []
    : [Buffer.from(typeof body === "string" ? body : JSON.stringify(body))]
  const req = Readable.from(payload) as Readable & {
    method: string
    url: string
    headers: Record<string, string>
  }
  req.method = method
  req.url = url
  req.headers = { "content-type": "application/json" }
  return req
}

function createMockResponse(onEnd?: () => void) {
  let statusCode = 200
  const headers = new Map<string, string>()
  let body = ""
  let resolver: (() => void) | null = null
  const done = new Promise<void>((resolve) => {
    resolver = resolve
  })

  const res = {
    get statusCode() {
      return statusCode
    },
    set statusCode(value: number) {
      statusCode = value
    },
    setHeader(name: string, value: string) {
      headers.set(name.toLowerCase(), value)
    },
    writeHead(code: number, nextHeaders?: Record<string, string>) {
      statusCode = code
      for (const [name, value] of Object.entries(nextHeaders ?? {})) {
        headers.set(name.toLowerCase(), value)
      }
    },
    end(chunk?: string | Buffer) {
      if (typeof chunk !== "undefined") {
        body += chunk.toString()
      }
      onEnd?.()
      resolver?.()
    },
  }

  return {
    res,
    done,
    getBody: () => body,
    getHeader: (name: string) => headers.get(name.toLowerCase()),
  }
}

describe("BlueBubbles sense runtime", () => {
  beforeEach(() => {
    vi.resetModules()
    resetMocks()
  })

  afterEach(() => {
    vi.useRealTimers()
    vi.restoreAllMocks()
    for (const dir of tempDirs.splice(0)) {
      fs.rmSync(dir, { recursive: true, force: true })
    }
  })

  it("handles DM threaded messages on the shared chat trunk and preserves the threaded send target", async () => {
    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmThreadPayload)

    expect(mocks.sessionPath).toHaveBeenCalledWith(
      "friend-uuid",
      "bluebubbles",
      "chat:any;-;owner@example.test",
    )
    expect(mocks.buildSystem).toHaveBeenCalledWith(
      "bluebubbles",
      {},
      expect.objectContaining({
        friend: expect.objectContaining({ id: "friend-uuid" }),
        channel: expect.objectContaining({ channel: "bluebubbles" }),
      }),
    )
    expect(mocks.runAgent).toHaveBeenCalledWith(
      expect.arrayContaining([
        expect.objectContaining({ role: "system", content: "system prompt" }),
        expect.objectContaining({
          role: "user",
          content: "threaded reply",
        }),
      ]),
      expect.any(Object),
      "bluebubbles",
      expect.any(AbortSignal),
      expect.objectContaining({
        toolContext: expect.objectContaining({
          context: expect.objectContaining({
            friend: expect.objectContaining({ id: "friend-uuid" }),
          }),
        }),
      }),
    )
    expect(mocks.sendText).toHaveBeenCalledWith(
      expect.objectContaining({
        chat: expect.objectContaining({ chatGuid: "any;-;owner@example.test" }),
        replyToMessageGuid: "C4B2E437-A373-43F6-9740-9CD84E5893A0",
        text: "got it",
      }),
    )
    expect(mocks.postTurnTrim).toHaveBeenCalledTimes(1)
    expect(mocks.accumulateFriendTokens).toHaveBeenCalledWith(
      expect.anything(),
      "friend-uuid",
      expect.objectContaining({ total_tokens: 15 }),
    )
  })

  it("includes replied-to text in inbound content when getMessageText returns text", async () => {
    mocks.getMessageText.mockResolvedValueOnce("This is the original message being replied to")

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmThreadPayload)

    const userContent = lastUserMessageContent()
    expect(userContent).toBe("threaded reply")
    expect(firstRunAgentOptions().orientationFrame.source).toMatchObject({
      replyingToText: "This is the original message being replied to",
    })
  })

  it.each([
    { kind: "the agent's own message", replied: { text: "want it on your PocketBook?", fromMe: true }, want: { replyingToText: "want it on your PocketBook?", replyingToAuthor: "agent" } },
    { kind: "the person's own message", replied: { text: "add milk", fromMe: false, senderAddress: "owner@example.test" }, want: { replyingToText: "add milk", replyingToAuthor: "person" } },
    { kind: "someone else's message", replied: { text: "see you at 6", fromMe: false, senderAddress: "+15555550100" }, want: { replyingToText: "see you at 6", replyingToAuthor: "other" } },
    { kind: "a message with no sender", replied: { text: "hello", fromMe: false }, want: { replyingToText: "hello", replyingToAuthor: "other" } },
  ])("says whose words an iMessage reply quotes: $kind (2026-10-29)", async ({ replied, want }) => {
    mocks.getRepliedMessage = vi.fn(async () => replied)

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmThreadPayload)

    expect(mocks.getMessageText).not.toHaveBeenCalled()
    expect(firstRunAgentOptions().orientationFrame.source).toMatchObject(want)
  })

  it("names the message a tapback points at from the BlueBubbles server, through the shared reaction resolver (2026-11-23)", async () => {
    mocks.getRepliedMessage = vi.fn(async () => ({ text: "are voice notes working?", fromMe: true }))

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(reactionPayload)

    expect(mocks.getRepliedMessage).toHaveBeenCalledWith("CB4EB152-A678-4F0E-8075-1AB09B5496F8")
    expect(JSON.stringify(mocks.runAgent.mock.calls[0]?.[0])).toContain('loved your message: \\"are voice notes working?\\"')
  })

  it("falls back to the message text alone, and to saying the tapback's target is unknown (2026-11-23)", async () => {
    const bluebubbles = await import("../../../senses/bluebubbles")
    const mutation = { kind: "mutation", mutationType: "reaction", targetMessageGuid: "T1", textForAgent: "loved an unidentified message", reaction: { raw: "love", verb: "loved", noun: "love", action: "add", canonicalValue: "love" } } as any
    mocks.getMessageText.mockResolvedValueOnce("dinner at 7?")
    expect((await bluebubbles.nameBlueBubblesReactionTarget(mutation, { getMessageText: mocks.getMessageText })).textForAgent).toBe('loved a message: "dinner at 7?"')
    expect(await bluebubbles.nameBlueBubblesReactionTarget(mutation, { getMessageText: mocks.getMessageText })).toBe(mutation)
    expect(await bluebubbles.nameBlueBubblesReactionTarget(mutation, { getMessageText: mocks.getMessageText, getRepliedMessage: async () => null })).toBe(mutation)
    const edit = { ...mutation, mutationType: "edit" }
    expect(await bluebubbles.nameBlueBubblesReactionTarget(edit, { getMessageText: mocks.getMessageText })).toBe(edit)
    const untargeted = { ...mutation, targetMessageGuid: undefined }
    expect(await bluebubbles.nameBlueBubblesReactionTarget(untargeted, { getMessageText: mocks.getMessageText })).toBe(untargeted)
    const undecoded = { ...mutation, reaction: undefined }
    expect(await bluebubbles.nameBlueBubblesReactionTarget(undecoded, { getMessageText: mocks.getMessageText })).toBe(undecoded)
  })

  it("frames no reply when the replied-to message can't be fetched (2026-10-29)", async () => {
    mocks.getRepliedMessage = vi.fn(async () => { throw new Error("offline") })

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmThreadPayload)

    expect(firstRunAgentOptions().orientationFrame.source.replyingToText).toBeUndefined()
    expect(firstRunAgentOptions().orientationFrame.source.replyingToAuthor).toBeUndefined()
  })

  it("keeps group observe turns model-visible while recording no unearned visible completion", async () => {
    mocks.runAgent.mockImplementationOnce(async (_messages: any, callbacks: any) => {
      callbacks.onModelStart()
      return {
        outcome: "observed",
        usage: {
          input_tokens: 10,
          output_tokens: 1,
          reasoning_tokens: 0,
          total_tokens: 11,
        },
      }
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.handleBlueBubblesEvent(groupThreadPayload)

    expect(result).toEqual(
      expect.objectContaining({
        handled: true,
        notifiedAgent: false,
        kind: "message",
        reason: "no_visible_reply",
      }),
    )
    expect(mocks.handleInboundTurn).toHaveBeenCalledTimes(1)
    expect(mocks.runAgent).toHaveBeenCalledTimes(1)
    expect(mocks.markChatRead).not.toHaveBeenCalled()
    expect(mocks.setTyping).not.toHaveBeenCalled()
    expect(mocks.sendText).not.toHaveBeenCalled()
    expect(mocks.postTurnTrim).toHaveBeenCalledTimes(1)
  })

  it("keeps group observe tool turns silent even when the engine emits observe callbacks", async () => {
    mocks.runAgent.mockImplementationOnce(async (_messages: any, callbacks: any) => {
      callbacks.onModelStart()
      callbacks.onToolStart("observe", { reason: "not for me" })
      callbacks.onToolEnd("observe", "not for me", true)
      return {
        outcome: "observed",
        usage: {
          input_tokens: 10,
          output_tokens: 1,
          reasoning_tokens: 0,
          total_tokens: 11,
        },
      }
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(groupThreadPayload)

    expect(mocks.markChatRead).not.toHaveBeenCalled()
    expect(mocks.setTyping).not.toHaveBeenCalled()
    expect(mocks.sendText).not.toHaveBeenCalled()
  })

  describe("a message in answer form", () => {
    const answerPayload = (text: string, extra: Record<string, unknown> = {}) => ({ ...dmTopLevelPayload, data: { ...dmTopLevelPayload.data, text, ...extra } })

    it("goes to the daemon by GUID alone, and is no chat turn once it answers a letter (2026-11-26)", async () => {
      const bluebubbles = await import("../../../senses/bluebubbles")
      const answerLetter = vi.fn(async () => true)
      const result = await bluebubbles.handleBlueBubblesEvent(answerPayload("L7 2"), { answerLetter })
      expect(answerLetter).toHaveBeenCalledWith(expect.any(String), dmTopLevelPayload.data.guid)
      expect(result).toMatchObject({ handled: true, notifiedAgent: false, reason: "letter_answered" })
      expect(mocks.runAgent).not.toHaveBeenCalled()
    })

    it("is an ordinary chat turn when it answers nothing or the daemon can't be asked", async () => {
      const bluebubbles = await import("../../../senses/bluebubbles")
      await bluebubbles.handleBlueBubblesEvent(answerPayload("L7 2"), { answerLetter: vi.fn(async () => false) })
      expect(mocks.runAgent).toHaveBeenCalledTimes(1)
      await bluebubbles.handleBlueBubblesEvent(answerPayload("L7 1", { guid: "other-guid" }), { answerLetter: vi.fn(async () => { throw new Error("daemon down") }) })
      expect(mocks.runAgent).toHaveBeenCalledTimes(2)
    })

    it("asks the daemon over its socket by default, which tests never reach, so it stays a chat turn", async () => {
      const bluebubbles = await import("../../../senses/bluebubbles")
      await bluebubbles.handleBlueBubblesEvent(answerPayload("L7 2"))
      expect(mocks.runAgent).toHaveBeenCalledTimes(1)
    })

    it("isn't sent for ordinary text or a group chat", async () => {
      const bluebubbles = await import("../../../senses/bluebubbles")
      const answerLetter = vi.fn(async () => true)
      await bluebubbles.handleBlueBubblesEvent(answerPayload("about L7, I pick 2"), { answerLetter })
      await bluebubbles.handleBlueBubblesEvent({ ...groupThreadPayload, data: { ...groupThreadPayload.data, text: "L7 2" } }, { answerLetter })
      expect(answerLetter).not.toHaveBeenCalled()
    })
  })

  it("tells the daemon of each message the person sends one-to-one, for the seen of a letter, without waiting on it (2026-11-27)", async () => {
    const bluebubbles = await import("../../../senses/bluebubbles")
    // The daemon never answers here, so the turn running at all shows nothing waits on it.
    const letterSeen = vi.fn(() => new Promise<boolean>(() => {}))
    await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload, { letterSeen })
    expect(letterSeen).toHaveBeenCalledWith(expect.any(String), dmTopLevelPayload.data.guid)
    expect(mocks.runAgent).toHaveBeenCalledTimes(1)
    // A group chat is no letter's chat, and this side's own message is no sign the person read anything.
    await bluebubbles.handleBlueBubblesEvent(groupThreadPayload, { letterSeen })
    await bluebubbles.handleBlueBubblesEvent({ ...dmTopLevelPayload, data: { ...dmTopLevelPayload.data, guid: "seen-by-reply-own", isFromMe: true } }, { letterSeen })
    expect(letterSeen).toHaveBeenCalledTimes(1)
    // A daemon that can't be told only loses the "seen"; the message is still a turn.
    const failing = vi.fn(async () => { throw new Error("daemon down") })
    await bluebubbles.handleBlueBubblesEvent({ ...dmTopLevelPayload, data: { ...dmTopLevelPayload.data, guid: "seen-by-reply-2" } }, { letterSeen: failing })
    expect(failing).toHaveBeenCalledTimes(1)
    expect(mocks.runAgent).toHaveBeenCalledTimes(3)
  })

  it("routes top-level and threaded DM turns into the same persisted chat trunk", async () => {
    const bluebubbles = await import("../../../senses/bluebubbles")

    await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)
    await bluebubbles.handleBlueBubblesEvent(dmThreadPayload)

    expect(mocks.sessionPath).toHaveBeenNthCalledWith(
      1,
      "friend-uuid",
      "bluebubbles",
      "chat:any;-;owner@example.test",
    )
    expect(mocks.sessionPath).toHaveBeenNthCalledWith(
      2,
      "friend-uuid",
      "bluebubbles",
      "chat:any;-;owner@example.test",
    )
  })

  it("separates threaded inbound metadata into the orientation frame", async () => {
    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmThreadPayload)

    expect(lastUserMessageContent()).toBe("threaded reply")
    expect(firstRunAgentOptions().orientationFrame).toMatchObject({
      channel: "bluebubbles",
      currentUserSpeech: ["threaded reply"],
      source: {
        kind: "bluebubbles",
        lane: "thread",
        threadId: "54D4109C-7170-41A1-8161-F6F8C863CC0D",
        defaultReplyTarget: "current_lane",
      },
    })
  })

  it("separates top-level inbound metadata into the orientation frame", async () => {
    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)

    expect(lastUserMessageContent()).toBe("top-level follow-up")
    expect(firstRunAgentOptions().orientationFrame.source).toMatchObject({
      kind: "bluebubbles",
      lane: "top_level",
      defaultReplyTarget: "top_level",
    })
  })

  it("keeps the observed group actor distinct from membership-only participants and tools receive only the capture locator", async () => {
    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(groupOrientationPayload)

    const capture = mocks.writeSemanticCapture.mock.calls[0]?.[1]
    expect(capture).toBeDefined()
    expect(firstRunAgentOptions().orientationFrame.source).toMatchObject({
      kind: "bluebubbles",
      authority: "presentation_only",
      conversationKind: "group",
      event: {
        provider: "bluebubbles",
        kind: "message",
        sourceEventType: "new-message",
        fromMe: false,
      },
      actor: {
        role: "observed_actor",
        provider: "imessage-handle",
        externalId: "ari@example.test",
      },
      participants: [
        {
          role: "group_participant_only",
          provider: "imessage-handle",
          externalId: "sam@example.test",
        },
      ],
    })
    expect(firstRunAgentOptions().orientationFrame.source.participants).not.toEqual(
      expect.arrayContaining([
        expect.objectContaining({ externalId: "ari@example.test" }),
      ]),
    )

    // A person's message the sense received: the one origin the mailbox's answer reader trusts.
    expect(firstRunAgentOptions().toolContext.turnOrigin).toBe("sense-ingress")
    const ingressEvidence = firstRunAgentOptions().toolContext.currentIngressEvidence
    expect(ingressEvidence).toEqual({
      schemaVersion: 1,
      provider: "bluebubbles",
      captureKeyHash: capture.keyHash,
    })
    expect(Object.keys(ingressEvidence)).toEqual([
      "schemaVersion",
      "provider",
      "captureKeyHash",
    ])
    expect(firstRunAgentOptions().toolContext.agentRoot).toBe(mocks.getAgentRoot())
    expect(ingressEvidence).not.toHaveProperty("actor")
    expect(ingressEvidence).not.toHaveProperty("request")
    expect(ingressEvidence).not.toHaveProperty("participants")
  })

  it("does not let transport repair replace the captured actor or from-me observation", async () => {
    mocks.repairEvent.mockImplementationOnce(async (event: any) => ({
      ...event,
      fromMe: true,
      sender: {
        ...event.sender,
        externalId: "sam@example.test",
        rawId: "sam@example.test",
        displayName: "Sam",
      },
    }))
    const bluebubbles = await import("../../../senses/bluebubbles")

    await bluebubbles.handleBlueBubblesEvent(groupOrientationPayload)

    expect(firstRunAgentOptions().orientationFrame).toMatchObject({
      currentUserSpeech: ["ari@example.test: please end the report"],
      source: {
        event: { fromMe: false },
        actor: {
          role: "observed_actor",
          externalId: "ari@example.test",
        },
        participants: [{
          role: "group_participant_only",
          externalId: "sam@example.test",
        }],
      },
    })
  })

  it("shows a group edit to the agent as a turn without re-fetching it", async () => {
    mocks.repairEvent.mockRejectedValueOnce(new Error("must not repair a GUID-routed edit"))
    const bluebubbles = await import("../../../senses/bluebubbles")

    const result = await bluebubbles.handleBlueBubblesEvent({
      ...groupOrientationPayload,
      type: "updated-message",
      data: {
        ...groupOrientationPayload.data,
        guid: "SYNTHETIC-GROUP-ORIENTATION-EDIT",
        text: "please end the edited report",
        dateEdited: 1772947805000,
      },
    })

    expect(result).toEqual(expect.objectContaining({ handled: true, notifiedAgent: true }))
    expect(mocks.repairEvent).not.toHaveBeenCalled()
    expect(mocks.runAgent).toHaveBeenCalledTimes(1)
    expect(JSON.stringify(firstRunAgentMessages())).toContain("edited their message to: \\\"please end the edited report\\\"")
  })

  it("a deferred record is in the session before the friend's next message", async () => {
    outbound.drain.mockClear()
    const loadsBefore = mocks.loadSession.mock.invocationCallOrder.length
    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmThreadPayload)
    expect(outbound.drain).toHaveBeenCalledWith(mocks.getAgentRoot(), expect.any(String), "bluebubbles", expect.stringMatching(/^chat:/), expect.objectContaining({ ownerId: "bluebubbles-test-owner" }))
    // Every session load in this turn comes after the drain.
    const loads = mocks.loadSession.mock.invocationCallOrder.slice(loadsBefore)
    expect(loads.length).toBeGreaterThan(0)
    expect(outbound.drain.mock.invocationCallOrder[0]!).toBeLessThan(Math.min(...loads))
    // And again once the turn is over, so a message sent while it ran goes in now, not with the next one.
    expect(outbound.drain).toHaveBeenCalledTimes(2)
    expect(outbound.drain.mock.invocationCallOrder[1]!).toBeGreaterThan(Math.max(...loads))
  })

  it("detects obsolete sibling thread lanes without deleting them before loading the shared chat trunk", async () => {
    const dir = makeTempDir()
    const trunk = path.join(dir, "chat_any;-;owner@example.test.json")
    const staleThread = path.join(dir, "chat_any;-;owner@example.test_thread_123.json")
    const unrelatedThread = path.join(dir, "chat_any;-;someoneelse_thread_999.json")
    writeFile(trunk)
    writeFile(staleThread)
    writeFile(unrelatedThread)
    mocks.sessionPath.mockReturnValueOnce(trunk)

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmThreadPayload)

    expect(mocks.loadSession).toHaveBeenCalledWith(trunk)
    expect(fs.existsSync(trunk)).toBe(true)
    expect(fs.existsSync(staleThread)).toBe(true)
    expect(fs.existsSync(unrelatedThread)).toBe(true)
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(
      expect.objectContaining({
        level: "warn",
        event: "senses.bluebubbles_thread_lane_artifacts_detected",
        meta: expect.objectContaining({
          sessionPath: trunk,
          artifactCount: 1,
        }),
      }),
    )
  })

  it("defaults top-level inbound turns to top-level outbound replies", async () => {
    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)

    expect(mocks.sendText).toHaveBeenCalledWith(
      expect.objectContaining({
        chat: expect.objectContaining({ chatGuid: "any;-;owner@example.test" }),
        replyToMessageGuid: undefined,
        text: "got it",
      }),
    )
  })

  it("lets the turn widen a threaded inbound reply back to top-level", async () => {
    let selectionMessage = ""
    mocks.runAgent.mockImplementationOnce(async (_messages, callbacks, _channel, _signal, options) => {
      selectionMessage = options.toolContext.chatActions.setReplyTarget({ target: "top_level" })
      callbacks.onModelStart()
      callbacks.onTextChunk("got it")
      return {
        usage: { input_tokens: 1, output_tokens: 1, reasoning_tokens: 0, total_tokens: 2 },
      }
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmThreadPayload)

    expect(mocks.sendText).toHaveBeenCalledWith(
      expect.objectContaining({
        chat: expect.objectContaining({ chatGuid: "any;-;owner@example.test" }),
        replyToMessageGuid: undefined,
        text: "got it",
      }),
    )
    expect(selectionMessage).toBe("bluebubbles reply target override: top_level")
  })

  it("surfaces recent active lanes so the agent can target another thread explicitly", async () => {
    mocks.loadSession.mockReturnValueOnce({
      messages: [
        { role: "system", content: "system prompt" },
        {
          role: "user",
          content:
            "[conversation scope: existing chat trunk | current inbound lane: thread | current thread id: THREAD-OLD | default outbound target for this turn: current_lane]\nold thread topic",
        },
        {
          role: "user",
          content:
            "[conversation scope: existing chat trunk | current inbound lane: top_level | default outbound target for this turn: top_level]\nrecent top-level topic",
        },
      ],
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmThreadPayload)

    expect(lastUserMessageContent()).toBe("threaded reply")
    expect(firstRunAgentOptions().orientationFrame.source.recentLanes).toEqual([
      { key: "top_level", label: "top_level", snippet: "recent top-level topic" },
      { key: "thread:THREAD-OLD", label: "thread:THREAD-OLD", snippet: "old thread topic" },
    ])
    expect(firstRunAgentOptions().orientationFrame.source.routingHint).toContain("use set_reply_target")
  })

  it("extracts recent active lanes from multimodal trunk history too", async () => {
    mocks.loadSession.mockReturnValueOnce({
      messages: [
        { role: "system", content: "system prompt" },
        {
          role: "user",
          content: [
            {
              type: "text",
              text:
                "[conversation scope: existing chat trunk | current inbound lane: thread | current thread id: THREAD-MEDIA | default outbound target for this turn: current_lane]\nmedia thread topic",
            },
            {
              type: "image_url",
              image_url: { url: "data:image/png;base64,AAAA" },
            },
          ],
        },
      ],
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)

    expect(lastUserMessageContent()).toBe("top-level follow-up")
    expect(firstRunAgentOptions().orientationFrame.source.recentLanes).toEqual([
      { key: "thread:THREAD-MEDIA", label: "thread:THREAD-MEDIA", snippet: "media thread topic" },
    ])
    expect(firstRunAgentOptions().orientationFrame.source.routingHint).toContain("use set_reply_target")
  })

  it("skips nested recent-lane metadata when summarizing historical top-level text", async () => {
    mocks.loadSession.mockReturnValueOnce({
      messages: [
        { role: "system", content: "system prompt" },
        {
          role: "user",
          content:
            "[conversation scope: existing chat trunk | current inbound lane: top_level | default outbound target for this turn: top_level]\n[recent active lanes]\n- thread:THREAD-OLDER: older thread topic\n[routing control: use set_reply_target with target=top_level to widen back out, or target=thread plus a listed thread id to route into a specific active thread]\nactual top-level body",
        },
      ],
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmThreadPayload)

    expect(lastUserMessageContent()).toBe("threaded reply")
    expect(firstRunAgentOptions().orientationFrame.source.recentLanes).toEqual([
      { key: "top_level", label: "top_level", snippet: "actual top-level body" },
    ])
  })

  it("skips routing-control metadata when summarizing historical thread text", async () => {
    mocks.loadSession.mockReturnValueOnce({
      messages: [
        { role: "system", content: "system prompt" },
        {
          role: "user",
          content:
            "[conversation scope: existing chat trunk | current inbound lane: thread | current thread id: THREAD-META | default outbound target for this turn: current_lane]\n[routing control: use set_reply_target with target=top_level to widen back out, or target=thread plus a listed thread id to route into a specific active thread]\nactual threaded body",
        },
      ],
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)

    expect(lastUserMessageContent()).toBe("top-level follow-up")
    expect(firstRunAgentOptions().orientationFrame.source.recentLanes).toEqual([
      { key: "thread:THREAD-META", label: "thread:THREAD-META", snippet: "actual threaded body" },
    ])
    expect(firstRunAgentOptions().orientationFrame.source.routingHint).toContain("use set_reply_target")
  })

  it("ignores empty or irrelevant historical user entries and falls back when a lane has no body text", async () => {
    mocks.loadSession.mockReturnValueOnce({
      messages: [
        { role: "system", content: "system prompt" },
        {
          role: "user",
          content: [
            {
              type: "image_url",
              image_url: { url: "data:image/png;base64,BBBB" },
            },
          ],
        },
        { role: "user", content: "plain text without lane metadata" },
        {
          role: "user",
          content:
            "[conversation scope: existing chat trunk | current inbound lane: top_level | default outbound target for this turn: top_level]",
        },
      ],
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmThreadPayload)

    expect(lastUserMessageContent()).toBe("threaded reply")
    expect(firstRunAgentOptions().orientationFrame.source.recentLanes).toEqual([
      { key: "top_level", label: "top_level", snippet: "(no recent text)" },
    ])
  })

  it("ignores historical entries with unsupported content payloads", async () => {
    mocks.loadSession.mockReturnValueOnce({
      messages: [
        { role: "system", content: "system prompt" },
        {
          role: "user",
          content: {
            type: "input_file",
            file_id: "file-123",
          } as unknown as OpenAI.ChatCompletionMessageParam["content"],
        },
      ],
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmThreadPayload)

    expect(lastUserMessageContent()).toBe("threaded reply")
    expect(firstRunAgentOptions().orientationFrame.source.recentLanes).toBeUndefined()
    expect(firstRunAgentOptions().orientationFrame.source.routingHint).toContain("use set_reply_target")
  })

  it("lets the turn explicitly stay in the current inbound lane", async () => {
    let selectionMessage = ""
    mocks.runAgent.mockImplementationOnce(async (_messages, callbacks, _channel, _signal, options) => {
      selectionMessage = options.toolContext.chatActions.setReplyTarget({ target: "current_lane" })
      callbacks.onModelStart()
      callbacks.onTextChunk("staying here")
      return {
        usage: { input_tokens: 1, output_tokens: 1, reasoning_tokens: 0, total_tokens: 2 },
      }
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmThreadPayload)

    expect(mocks.sendText).toHaveBeenCalledWith(
      expect.objectContaining({
        replyToMessageGuid: "C4B2E437-A373-43F6-9740-9CD84E5893A0",
        text: "staying here",
      }),
    )
    expect(selectionMessage).toBe("bluebubbles reply target: using default for this turn (current_lane)")
  })

  it("treats current_lane on a top-level inbound turn as top-level", async () => {
    mocks.runAgent.mockImplementationOnce(async (_messages, callbacks, _channel, _signal, options) => {
      options.toolContext.chatActions.setReplyTarget({ target: "current_lane" })
      callbacks.onModelStart()
      callbacks.onTextChunk("still top-level")
      return {
        usage: { input_tokens: 1, output_tokens: 1, reasoning_tokens: 0, total_tokens: 2 },
      }
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)

    expect(mocks.sendText).toHaveBeenCalledWith(
      expect.objectContaining({
        replyToMessageGuid: undefined,
        text: "still top-level",
      }),
    )
  })

  it("limits surfaced active lanes to the five most recent unique lanes", async () => {
    mocks.loadSession.mockReturnValueOnce({
      messages: [
        { role: "system", content: "system prompt" },
        { role: "user", content: "plain text without lane metadata" },
        {
          role: "user",
          content:
            "[conversation scope: existing chat trunk | current inbound lane: thread | current thread id: THREAD-OLD-1 | default outbound target for this turn: current_lane]\nfirst thread",
        },
        {
          role: "user",
          content:
            "[conversation scope: existing chat trunk | current inbound lane: top_level | default outbound target for this turn: top_level]\nnewest top-level",
        },
        {
          role: "user",
          content:
            "[conversation scope: existing chat trunk | current inbound lane: thread | current thread id: THREAD-OLD-2 | default outbound target for this turn: current_lane]\nsecond thread",
        },
        {
          role: "user",
          content:
            "[conversation scope: existing chat trunk | current inbound lane: thread | current thread id: THREAD-OLD-3 | default outbound target for this turn: current_lane]\nthird thread",
        },
        {
          role: "user",
          content:
            "[conversation scope: existing chat trunk | current inbound lane: thread | current thread id: THREAD-OLD-4 | default outbound target for this turn: current_lane]\nfourth thread",
        },
        {
          role: "user",
          content:
            "[conversation scope: existing chat trunk | current inbound lane: thread | current thread id: THREAD-OLD-5 | default outbound target for this turn: current_lane]\nfifth thread",
        },
        {
          role: "user",
          content:
            "[conversation scope: existing chat trunk | current inbound lane: thread | current thread id: THREAD-OLD-5 | default outbound target for this turn: current_lane]\nduplicate fifth thread",
        },
      ],
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmThreadPayload)

    expect(lastUserMessageContent()).toBe("threaded reply")
    expect(firstRunAgentOptions().orientationFrame.source.recentLanes).toEqual([
      { key: "thread:THREAD-OLD-5", label: "thread:THREAD-OLD-5", snippet: "duplicate fifth thread" },
      { key: "thread:THREAD-OLD-4", label: "thread:THREAD-OLD-4", snippet: "fourth thread" },
      { key: "thread:THREAD-OLD-3", label: "thread:THREAD-OLD-3", snippet: "third thread" },
      { key: "thread:THREAD-OLD-2", label: "thread:THREAD-OLD-2", snippet: "second thread" },
      { key: "top_level", label: "top_level", snippet: "newest top-level" },
    ])
  })

  it("lets the turn route only the final reply into a specific active thread", async () => {
    mocks.loadSession.mockReturnValueOnce({
      messages: [
        { role: "system", content: "system prompt" },
        {
          role: "user",
          content:
            "[conversation scope: existing chat trunk | current inbound lane: thread | current thread id: THREAD-OLD | default outbound target for this turn: current_lane]\nold thread topic",
        },
      ],
    })
    let selectionMessage = ""
    mocks.runAgent.mockImplementationOnce(async (_messages, callbacks, _channel, _signal, options) => {
      selectionMessage = options.toolContext.chatActions.setReplyTarget({
        target: "thread",
        messageId: "THREAD-OLD",
      })
      expect(options.toolContext.codingFeedback).toBeUndefined()
      callbacks.onModelStart()
      callbacks.onTextChunk("done")
      return {
        usage: { input_tokens: 1, output_tokens: 1, reasoning_tokens: 0, total_tokens: 2 },
      }
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)

    expect(mocks.sendText).toHaveBeenCalledTimes(1)
    expect(mocks.sendText).toHaveBeenCalledWith(
      expect.objectContaining({
        replyToMessageGuid: "THREAD-OLD",
        text: "done",
      }),
    )
    expect(selectionMessage).toBe("bluebubbles reply target override: thread:THREAD-OLD")
  })

  it("logs cleanup errors but still handles the turn on the shared chat trunk", async () => {
    const dir = makeTempDir()
    const trunk = path.join(dir, "chat_any;-;owner@example.test.json")
    writeFile(trunk)
    mocks.sessionPath.mockReturnValueOnce(trunk)
    const cleanupModule = await import("../../../senses/bluebubbles/session-cleanup")
    vi.spyOn(cleanupModule, "findObsoleteBlueBubblesThreadSessions").mockImplementation(() => {
      throw new Error("cleanup boom")
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmThreadPayload)

    expect(mocks.loadSession).toHaveBeenCalledWith(trunk)
    expect(mocks.runAgent).toHaveBeenCalledTimes(1)
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(
      expect.objectContaining({
        level: "warn",
        event: "senses.bluebubbles_thread_lane_cleanup_error",
        meta: expect.objectContaining({
          sessionPath: trunk,
          reason: "cleanup boom",
        }),
      }),
    )
  })

  it("captures string-thrown cleanup failures explicitly too", async () => {
    const dir = makeTempDir()
    const trunk = path.join(dir, "chat_any;-;owner@example.test.json")
    writeFile(trunk)
    mocks.sessionPath.mockReturnValueOnce(trunk)
    const cleanupModule = await import("../../../senses/bluebubbles/session-cleanup")
    vi.spyOn(cleanupModule, "findObsoleteBlueBubblesThreadSessions").mockImplementation(() => {
      throw "cleanup string"
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmThreadPayload)

    expect(mocks.loadSession).toHaveBeenCalledWith(trunk)
    expect(mocks.runAgent).toHaveBeenCalledTimes(1)
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(
      expect.objectContaining({
        level: "warn",
        event: "senses.bluebubbles_thread_lane_cleanup_error",
        meta: expect.objectContaining({
          sessionPath: trunk,
          reason: "cleanup string",
        }),
      }),
    )
  })

  it("keeps tool activity private for a tool-heavy turn and sends only the final reply", async () => {
    mocks.sendText
      .mockResolvedValueOnce({ messageGuid: "final-guid" })
    mocks.runAgent.mockImplementationOnce(async (_messages, callbacks) => {
      callbacks.onModelStart()
      callbacks.onToolStart("read_file", { path: "notes.txt" })
      callbacks.onToolEnd("read_file", "ok", true)
      callbacks.onTextChunk("got it")
      return {
        content: "got it",
        toolCalls: [],
        outputItems: [],
        usage: { input_tokens: 1, output_tokens: 1, reasoning_tokens: 0, total_tokens: 2 },
      }
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmThreadPayload)

    expect(mocks.markChatRead).toHaveBeenCalledTimes(1)
    expect(mocks.markChatRead).toHaveBeenNthCalledWith(1, expect.objectContaining({ chatGuid: "any;-;owner@example.test" }), expect.any(AbortSignal))
    expect(mocks.setTyping).toHaveBeenNthCalledWith(1, expect.objectContaining({ chatGuid: "any;-;owner@example.test" }), true, expect.any(AbortSignal))
    expect(mocks.markChatRead.mock.invocationCallOrder[0]).toBeLessThan(mocks.sendText.mock.invocationCallOrder[0])
    expect(mocks.setTyping.mock.invocationCallOrder[0]).toBeLessThan(mocks.sendText.mock.invocationCallOrder[0])
    expect(mocks.sendText).not.toHaveBeenCalledWith(expect.objectContaining({
      text: "reading notes.txt...",
    }))
    expect(mocks.sendText).toHaveBeenNthCalledWith(
      1,
      expect.objectContaining({
        chat: expect.objectContaining({ chatGuid: "any;-;owner@example.test" }),
        replyToMessageGuid: "C4B2E437-A373-43F6-9740-9CD84E5893A0",
        text: "got it",
      }),
    )
    expect(mocks.editMessage).not.toHaveBeenCalled()
    expect(mocks.setTyping).toHaveBeenNthCalledWith(2, expect.objectContaining({ chatGuid: "any;-;owner@example.test" }), false, expect.any(AbortSignal))
  })

  it("suppresses raw browser MCP tool progress in BlueBubbles", async () => {
    mocks.runAgent.mockImplementationOnce(async (_messages, callbacks) => {
      callbacks.onModelStart()
      callbacks.onToolStart("browser_navigate", { url: "https://www.sbb.ch/en" })
      callbacks.onToolEnd("browser_navigate", "ok", true)
      callbacks.onToolStart("browser_snapshot", { depth: "3" })
      callbacks.onToolEnd("browser_snapshot", "ok", true)
      callbacks.onToolStart("browser_click", { element: "Reject cookies" })
      callbacks.onToolEnd("browser_click", "ok", true)
      callbacks.onToolStart("browser_type", { element: "From", text: "Basel SBB" })
      callbacks.onToolEnd("browser_type", "ok", true)
      callbacks.onToolStart("browser_wait_for", { time: "2" })
      callbacks.onToolEnd("browser_wait_for", "ok", true)
      callbacks.onTextChunk("I found the best train.")
      return {
        content: "I found the best train.",
        toolCalls: [],
        outputItems: [],
        usage: { input_tokens: 1, output_tokens: 1, reasoning_tokens: 0, total_tokens: 2 },
      }
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmThreadPayload)

    const sentTexts = mocks.sendText.mock.calls.map((call: any[]) => call[0]?.text)
    expect(sentTexts).toEqual(["I found the best train."])
    expect(sentTexts.join("\n")).not.toMatch(/browser_(navigate|snapshot|click|type|wait_for)/)
  })

  it("uses typing only for the first phase of a short turn and sends only the final reply visibly", async () => {
    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmThreadPayload)

    expect(mocks.markChatRead).toHaveBeenCalledTimes(1)
    expect(mocks.markChatRead).toHaveBeenNthCalledWith(1, expect.objectContaining({ chatGuid: "any;-;owner@example.test" }), expect.any(AbortSignal))
    expect(mocks.setTyping).toHaveBeenNthCalledWith(1, expect.objectContaining({ chatGuid: "any;-;owner@example.test" }), true, expect.any(AbortSignal))
    expect(mocks.sendText).toHaveBeenCalledTimes(1)
    expect(mocks.sendText).toHaveBeenNthCalledWith(
      1,
      expect.objectContaining({
        chat: expect.objectContaining({ chatGuid: "any;-;owner@example.test" }),
        replyToMessageGuid: "C4B2E437-A373-43F6-9740-9CD84E5893A0",
        text: "got it",
      }),
    )
    expect(mocks.setTyping).toHaveBeenNthCalledWith(2, expect.objectContaining({ chatGuid: "any;-;owner@example.test" }), false, expect.any(AbortSignal))
    expect(mocks.markChatRead.mock.invocationCallOrder[0]).toBeLessThan(mocks.sendText.mock.invocationCallOrder[0])
    expect(mocks.setTyping.mock.invocationCallOrder[0]).toBeLessThan(mocks.sendText.mock.invocationCallOrder[0])
  })

  it("does not expose coding feedback as a BlueBubbles transport bypass", async () => {
    mocks.runAgent.mockImplementationOnce(async (_messages, callbacks, _channel, _signal, options) => {
      expect(options.toolContext.codingFeedback).toBeUndefined()
      callbacks.onModelStart()
      callbacks.onTextChunk("done")
      return {
        content: "done",
        toolCalls: [],
        outputItems: [],
        usage: { input_tokens: 1, output_tokens: 1, reasoning_tokens: 0, total_tokens: 2 },
      }
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmThreadPayload)

    const sentTexts = mocks.sendText.mock.calls.map((call: any[]) => call[0]?.text)
    expect(sentTexts).toEqual(["done"])
    expect(sentTexts).not.toContain("codex coding-001 completed: hi")
  })

  it("shows an edit to the agent as an ordinary turn, not a reaction signal", async () => {
    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.handleBlueBubblesEvent(editPayload)

    expect(result).toEqual(expect.objectContaining({ handled: true, notifiedAgent: true }))
    expect(mocks.runAgent).toHaveBeenCalledTimes(1)
    expect(firstRunAgentOptions()).not.toHaveProperty("isReactionSignal")
    expect(JSON.stringify(firstRunAgentMessages())).toContain("edited their message")
  })

  it("keeps a long silent turn text-transport quiet until the final reply", async () => {
    vi.useFakeTimers()
    mocks.runAgent.mockImplementationOnce(async (_messages, callbacks) => {
      callbacks.onModelStart()
      await vi.advanceTimersByTimeAsync(90_000)
      await flushAsyncWork()
      callbacks.onTextChunk("done")
      return {
        content: "done",
        toolCalls: [],
        outputItems: [],
        usage: { input_tokens: 1, output_tokens: 1, reasoning_tokens: 0, total_tokens: 2 },
      }
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    try {
      await bluebubbles.handleBlueBubblesEvent(dmThreadPayload)
    } finally {
      vi.useRealTimers()
    }

    expect(mocks.sendText.mock.calls.map((call: any[]) => call[0]?.text)).toEqual(["done"])
    expect(mocks.emitNervesEvent).not.toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_activity_error",
      meta: expect.objectContaining({ operation: "send_status" }),
    }))
  })

  it("delivers a reply that takes longer than two minutes instead of dropping it", async () => {
    vi.useFakeTimers()
    mocks.runAgent.mockImplementationOnce(async (_messages, callbacks) => {
      callbacks.onModelStart()
      await vi.advanceTimersByTimeAsync(125_000)
      await flushAsyncWork()
      callbacks.onTextChunk("worth the wait")
      return {
        content: "worth the wait",
        toolCalls: [],
        outputItems: [],
        usage: { input_tokens: 1, output_tokens: 1, reasoning_tokens: 0, total_tokens: 2 },
      }
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    try {
      await bluebubbles.handleBlueBubblesEvent(dmThreadPayload)
    } finally {
      vi.useRealTimers()
    }

    expect(mocks.sendText.mock.calls.map((call: any[]) => call[0]?.text)).toEqual(["worth the wait"])
    expect(mocks.emitNervesEvent).not.toHaveBeenCalledWith(expect.objectContaining({ event: "senses.bluebubbles_turn_timeout" }))
  })

  it("still attempts mark-read when typing-start transport fails and surfaces the activity warning", async () => {
    mocks.setTyping.mockRejectedValueOnce(new Error("typing transport down"))

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmThreadPayload)

    expect(mocks.markChatRead).toHaveBeenCalledTimes(1)
    expect(mocks.markChatRead).toHaveBeenCalledWith(
      expect.objectContaining({
        chatGuid: "any;-;owner@example.test",
      }),
      expect.any(AbortSignal),
    )
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(
      expect.objectContaining({
        level: "warn",
        event: "senses.bluebubbles_activity_error",
        meta: expect.objectContaining({
          operation: "typing_start",
          reason: "typing transport down",
        }),
      }),
    )
    expect(mocks.sendText).toHaveBeenCalledWith(
      expect.objectContaining({
        text: "got it",
      }),
    )
  })

  it("keeps a live turn that timed out before saying anything pending, and recovery answers it", async () => {
    vi.useFakeTimers()
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    mocks.handleInboundTurn.mockImplementationOnce(rejectWhenTurnAborts)

    const bluebubbles = await import("../../../senses/bluebubbles")
    const handling = bluebubbles.handleBlueBubblesEvent(dmThreadPayload)
    for (let attempt = 0; attempt < 10 && mocks.handleInboundTurn.mock.calls.length === 0; attempt++) {
      await vi.advanceTimersByTimeAsync(0)
      await flushAsyncWork()
    }
    expect(mocks.handleInboundTurn).toHaveBeenCalledTimes(1)

    await vi.advanceTimersByTimeAsync(600_000)
    await expect(handling).resolves.toEqual(expect.objectContaining({
      handled: true,
      notifiedAgent: false,
      reason: "turn_timeout",
    }))

    expect(mocks.sendText).not.toHaveBeenCalledWith(expect.objectContaining({
      text: expect.stringContaining("live iMessage turn timed out"),
    }))
    expect(mocks.writeSemanticHandled).not.toHaveBeenCalled()
    expect(mocks.listPendingSemanticCaptures("testagent")).toHaveLength(1)

    const recovery = bluebubbles.recoverCapturedBlueBubblesInboundMessages()
    await vi.advanceTimersByTimeAsync(0)
    await expect(recovery).resolves.toEqual(expect.objectContaining({ recovered: 1, failed: 0 }))
    expect(mocks.sendText).toHaveBeenCalledWith(expect.objectContaining({ text: "got it" }))
    expect(mocks.listPendingSemanticCaptures("testagent")).toHaveLength(0)
  })

  it("records a turn that keeps timing out as abandoned after three attempts instead of retrying forever", async () => {
    vi.useFakeTimers()
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    mocks.handleInboundTurn.mockImplementation(rejectWhenTurnAborts)

    const bluebubbles = await import("../../../senses/bluebubbles")
    const live = bluebubbles.handleBlueBubblesEvent(dmThreadPayload)
    await vi.advanceTimersByTimeAsync(600_000)
    await expect(live).resolves.toEqual(expect.objectContaining({ reason: "turn_timeout" }))

    for (let attempt = 2; attempt <= 3; attempt++) {
      // Recovery spaces retries of one message by the autonomy budget's 10 minute duplicate window.
      await vi.advanceTimersByTimeAsync(60_000)
      const recovery = bluebubbles.recoverCapturedBlueBubblesInboundMessages()
      await vi.advanceTimersByTimeAsync(600_000)
      await recovery
      expect(mocks.handleInboundTurn).toHaveBeenCalledTimes(attempt)
    }

    expect(mocks.writeSemanticHandled).toHaveBeenCalledWith(
      "testagent",
      expect.objectContaining({ outcome: "message_observed" }),
    )
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_turn_abandoned",
    }))
    expect(mocks.listPendingSemanticCaptures("testagent")).toHaveLength(0)
    expect(mocks.sendText).not.toHaveBeenCalled()
  })

  it("does not replay a turn whose process died after it sent a mid-turn message, and keeps that send's outbound record", async () => {
    const tempAgentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(tempAgentRoot)
    mocks.handleInboundTurn.mockImplementationOnce(async (input: any) => {
      input.callbacks.onModelStart()
      input.callbacks.onTextChunk("checking on that now")
      await input.callbacks.flushNow()
      // The process dies here, before the turn ends.
      return new Promise(() => undefined)
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    void bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)
    await waitFor(() => mocks.sendText.mock.calls.length === 1)
    const [keyHash] = [...mocks.semanticCaptures.keys()] as string[]
    const saved = openTurnAttempts(tempAgentRoot, "bluebubbles").get(keyHash!)
    expect(saved).toMatchObject({ attempts: 1, spoke: [expect.objectContaining({ kind: "speak", outboundRecordId: expect.stringMatching(/^bbout_/) })] })
    expect(readBlueBubblesOutboundRecord(tempAgentRoot, saved!.spoke[0]!.outboundRecordId!)).toMatchObject({ status: "accepted", textLength: "checking on that now".length })

    // The next process starts fresh: the dead one's claim is gone and nothing it held in memory survives.
    mocks.semanticClaims.clear()
    vi.resetModules()
    const restarted = await import("../../../senses/bluebubbles")
    await restarted.recoverCapturedBlueBubblesInboundMessages()

    expect(mocks.handleInboundTurn).toHaveBeenCalledTimes(1)
    expect(mocks.sendText).toHaveBeenCalledTimes(1)
    expect(mocks.writeSemanticHandled).toHaveBeenCalledWith("testagent", expect.objectContaining({
      outcome: "message_observed",
      detailCode: "replay_after_visible_speech",
    }))
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_turn_abandoned",
      meta: expect.objectContaining({ reason: "replay", spokeBeforeEnd: true, sends: [expect.objectContaining({ kind: "speak", outboundRecordId: saved!.spoke[0]!.outboundRecordId })] }),
    }))
    expect(mocks.listPendingSemanticCaptures("testagent")).toHaveLength(0)
    expect(openTurnAttempts(tempAgentRoot, "bluebubbles").get(keyHash!)).toBeNull()
  })

  it("does not replay a turn whose process died after a tool in it messaged someone", async () => {
    const tempAgentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(tempAgentRoot)
    let toolStarted = false
    mocks.handleInboundTurn.mockImplementationOnce(async (input: any) => {
      input.callbacks.onToolStart("send_message", { friendId: "ari", channel: "telegram", content: "the build is out" })
      input.callbacks.onToolDispatch("send_message")
      toolStarted = true
      return new Promise(() => undefined)
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    void bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)
    await waitFor(() => toolStarted)

    mocks.semanticClaims.clear()
    vi.resetModules()
    const restarted = await import("../../../senses/bluebubbles")
    await restarted.recoverCapturedBlueBubblesInboundMessages()

    expect(mocks.handleInboundTurn).toHaveBeenCalledTimes(1)
    expect(mocks.writeSemanticHandled).toHaveBeenCalledWith("testagent", expect.objectContaining({
      outcome: "message_observed",
      detailCode: "replay_after_visible_speech",
    }))
  })

  it("keeps counting attempts across processes that die mid-turn, and records the capture once they are used up", async () => {
    // Recovery spaces retries of one message by the autonomy budget's 10 minute duplicate window; only the clock moves.
    vi.useFakeTimers({ toFake: ["Date"] })
    let now = Date.parse("2026-11-22T10:00:00.000Z")
    vi.setSystemTime(now)
    const tempAgentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(tempAgentRoot)
    mocks.handleInboundTurn.mockImplementation(() => new Promise(() => undefined))

    let current = await import("../../../senses/bluebubbles")
    void current.handleBlueBubblesEvent(dmTopLevelPayload)
    await waitFor(() => mocks.handleInboundTurn.mock.calls.length === 1)
    const [keyHash] = [...mocks.semanticCaptures.keys()] as string[]
    for (let attempt = 2; attempt <= 3; attempt++) {
      now += 11 * 60_000
      vi.setSystemTime(now)
      mocks.semanticClaims.clear()
      vi.resetModules()
      current = await import("../../../senses/bluebubbles")
      void current.recoverCapturedBlueBubblesInboundMessages()
      await waitFor(() => mocks.handleInboundTurn.mock.calls.length === attempt)
      expect(openTurnAttempts(tempAgentRoot, "bluebubbles").get(keyHash!)?.attempts).toBe(attempt)
    }

    vi.setSystemTime(now + 11 * 60_000)
    mocks.semanticClaims.clear()
    vi.resetModules()
    current = await import("../../../senses/bluebubbles")
    await current.recoverCapturedBlueBubblesInboundMessages()

    expect(mocks.handleInboundTurn).toHaveBeenCalledTimes(3)
    expect(mocks.writeSemanticHandled).toHaveBeenCalledWith("testagent", expect.objectContaining({
      outcome: "message_observed",
      detailCode: "turn_retries_exhausted",
    }))
    expect(mocks.listPendingSemanticCaptures("testagent")).toHaveLength(0)
    expect(mocks.sendText).not.toHaveBeenCalled()
  })

  it("records a turn whose tool messaged someone before the deadline, instead of replaying it", async () => {
    vi.useFakeTimers()
    const tempAgentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(tempAgentRoot)
    mocks.handleInboundTurn.mockImplementationOnce((input: any) => {
      input.callbacks.onToolStart("surface", { content: "ready" })
      input.callbacks.onToolDispatch("surface")
      return rejectWhenTurnAborts(input)
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const handling = bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)
    for (let attempt = 0; attempt < 20 && mocks.handleInboundTurn.mock.calls.length === 0; attempt++) {
      await vi.advanceTimersByTimeAsync(0)
      await flushAsyncWork()
    }
    await vi.advanceTimersByTimeAsync(600_000)
    await expect(handling).resolves.toEqual(expect.objectContaining({ reason: "turn_timeout", spokeBeforeEnd: true }))
    expect(mocks.listPendingSemanticCaptures("testagent")).toHaveLength(0)
    expect(mocks.writeSemanticHandled).toHaveBeenCalledWith("testagent", expect.objectContaining({
      detailCode: "turn_timeout_after_visible_speech",
    }))
  })

  it("releases the live webhook lane when timeout cleanup transport hangs", async () => {
    vi.useFakeTimers()
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    mocks.setTyping.mockImplementation(() => new Promise(() => undefined))
    mocks.handleInboundTurn.mockImplementationOnce((input: any) => {
      input.callbacks.onModelStart()
      return rejectWhenTurnAborts(input)
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const handling = bluebubbles.handleBlueBubblesEvent(dmThreadPayload)
    for (let attempt = 0; attempt < 10 && mocks.handleInboundTurn.mock.calls.length === 0; attempt++) {
      await vi.advanceTimersByTimeAsync(0)
      await flushAsyncWork()
    }
    expect(mocks.handleInboundTurn).toHaveBeenCalledTimes(1)

    await vi.advanceTimersByTimeAsync(600_000)
    await vi.advanceTimersByTimeAsync(4_000)
    await expect(handling).resolves.toEqual(expect.objectContaining({
      handled: true,
      notifiedAgent: false,
      reason: "turn_timeout",
    }))

    const { snapshotBlueBubblesActiveTurns } = await import("../../../senses/bluebubbles/active-turns")
    expect(snapshotBlueBubblesActiveTurns("testagent", 1)).toEqual(expect.objectContaining({
      activeTurnCount: 0,
      stalledTurnCount: 0,
    }))
    expect(bluebubbles.isBlueBubblesMessageInFlight("chat:any;-;owner@example.test", dmThreadPayload.data.guid)).toBe(false)
    expect(mocks.sendText).not.toHaveBeenCalledWith(expect.objectContaining({
      text: expect.stringContaining("live iMessage turn timed out"),
    }))
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_activity_cleanup_timeout",
      meta: expect.objectContaining({ operation: "finish" }),
    }))
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_activity_error",
      meta: expect.objectContaining({ operation: "typing_stop_fallback" }),
    }))
  })

  it("normalizes a non-error rejection from the emergency typing stop", async () => {
    vi.useFakeTimers()
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    let inactiveCalls = 0
    mocks.setTyping.mockImplementation((_chat: unknown, active: boolean) => {
      if (active) return Promise.resolve()
      inactiveCalls += 1
      return inactiveCalls === 1
        ? new Promise(() => undefined)
        : Promise.reject("fallback string failure")
    })
    mocks.handleInboundTurn.mockImplementationOnce((input: any) => {
      input.callbacks.onModelStart()
      return rejectWhenTurnAborts(input)
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const handling = bluebubbles.handleBlueBubblesEvent(dmThreadPayload)
    for (let attempt = 0; attempt < 10 && mocks.handleInboundTurn.mock.calls.length === 0; attempt++) {
      await vi.advanceTimersByTimeAsync(0)
      await flushAsyncWork()
    }

    await vi.advanceTimersByTimeAsync(600_000)
    await vi.advanceTimersByTimeAsync(4_000)
    await expect(handling).resolves.toEqual(expect.objectContaining({
      handled: true,
      notifiedAgent: false,
      reason: "turn_timeout",
    }))
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_activity_error",
      meta: expect.objectContaining({
        operation: "typing_stop_fallback",
        reason: "fallback string failure",
      }),
    }))
  })

  it("holds the canonical lane after final transport invocation until delivery fails", async () => {
    vi.useFakeTimers()
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    const hangingSend = createDeferred<{ messageGuid: string }>()
    mocks.sendText.mockImplementation(() => hangingSend.promise)

    const bluebubbles = await import("../../../senses/bluebubbles")
    let settled = false
    const handling = bluebubbles.handleBlueBubblesEvent(dmThreadPayload).finally(() => {
      settled = true
    })
    for (let attempt = 0; attempt < 10 && mocks.sendText.mock.calls.length === 0; attempt++) {
      await vi.advanceTimersByTimeAsync(0)
      await flushAsyncWork()
    }
    expect(mocks.sendText).toHaveBeenCalledTimes(1)
    const finalRequestSignal = mocks.sendText.mock.calls[0]?.[0]?.signal as AbortSignal | undefined
    expect(finalRequestSignal?.aborted).toBe(false)

    await vi.advanceTimersByTimeAsync(600_000)
    await flushAsyncWork()
    expect(settled).toBe(false)
    expect(finalRequestSignal?.aborted).toBe(false)

    hangingSend.reject(new Error("delivery aborted after timeout"))
    await expect(handling).resolves.toEqual(expect.objectContaining({
      handled: true,
      notifiedAgent: false,
      reason: "delivery_failed",
    }))

    const { snapshotBlueBubblesActiveTurns } = await import("../../../senses/bluebubbles/active-turns")
    expect(snapshotBlueBubblesActiveTurns("testagent", 1)).toEqual(expect.objectContaining({
      activeTurnCount: 0,
      stalledTurnCount: 0,
    }))
    expect(bluebubbles.isBlueBubblesMessageInFlight("chat:any;-;owner@example.test", dmThreadPayload.data.guid)).toBe(false)
    const { hasProcessedBlueBubblesMessage } = await import("../../../senses/bluebubbles/processed-log")
    expect(hasProcessedBlueBubblesMessage("testagent", "chat:any;-;owner@example.test", dmThreadPayload.data.guid)).toBe(false)
    expect(mocks.postTurnPersist).not.toHaveBeenCalled()
    expect(mocks.accumulateFriendTokens).not.toHaveBeenCalled()
    // The reply never reached the chat, so the message stays pending for recovery.
    expect(mocks.writeSemanticHandled).not.toHaveBeenCalled()
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_final_transport_failed",
      meta: expect.objectContaining({ reason: "delivery aborted after timeout" }),
    }))
  })

  it("commits an accepted final send that resolves after the timeout latch fires", async () => {
    vi.useFakeTimers()
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    const lateSend = createDeferred<{ messageGuid: string }>()
    mocks.sendText.mockImplementationOnce(() => lateSend.promise)

    const bluebubbles = await import("../../../senses/bluebubbles")
    let settled = false
    const handling = bluebubbles.handleBlueBubblesEvent(dmThreadPayload).finally(() => {
      settled = true
    })
    for (let attempt = 0; attempt < 10 && mocks.sendText.mock.calls.length === 0; attempt++) {
      await vi.advanceTimersByTimeAsync(0)
      await flushAsyncWork()
    }
    expect(mocks.sendText).toHaveBeenCalledTimes(1)
    const finalRequestSignal = mocks.sendText.mock.calls[0]?.[0]?.signal as AbortSignal | undefined
    expect(finalRequestSignal?.aborted).toBe(false)

    await vi.advanceTimersByTimeAsync(600_000)
    await flushAsyncWork()
    expect(settled).toBe(false)
    expect(finalRequestSignal?.aborted).toBe(false)

    lateSend.resolve({ messageGuid: "late-sent-guid" })
    await vi.advanceTimersByTimeAsync(0)
    await expect(handling).resolves.toEqual(expect.objectContaining({
      handled: true,
      notifiedAgent: true,
    }))

    expect(mocks.postTurnPersist).toHaveBeenCalledTimes(1)
    expect(mocks.writeSemanticHandled).toHaveBeenCalledWith(
      "testagent",
      expect.objectContaining({ outcome: "message_completed" }),
    )
  })

  it("suppresses a pipeline result that resolves only after the live turn timeout", async () => {
    vi.useFakeTimers()
    const latePipeline = createDeferred<any>()
    mocks.handleInboundTurn.mockReturnValueOnce(latePipeline.promise)
    const bluebubbles = await import("../../../senses/bluebubbles")
    const handling = bluebubbles.handleBlueBubblesEvent(dmThreadPayload)
    let settled = false
    void handling.finally(() => { settled = true })
    for (let attempt = 0; attempt < 10 && mocks.handleInboundTurn.mock.calls.length === 0; attempt++) {
      await vi.advanceTimersByTimeAsync(0)
      await flushAsyncWork()
    }

    await vi.advanceTimersByTimeAsync(600_000)
    await flushAsyncWork()
    expect(settled).toBe(false)

    latePipeline.resolve({ gateResult: { allowed: true } })
    await vi.advanceTimersByTimeAsync(0)
    await expect(handling).resolves.toEqual(expect.objectContaining({
      handled: true,
      notifiedAgent: false,
      reason: "turn_timeout",
    }))
    await flushAsyncWork()

    expect(mocks.sendText).not.toHaveBeenCalled()
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_timed_out_turn_suppressed",
      meta: expect.objectContaining({ messageGuid: dmThreadPayload.data.guid }),
    }))
  })

  it("starts group chat typing only after the agent commits to replying", async () => {
    mocks.runAgent.mockImplementationOnce(async (_messages: any, callbacks: any) => {
      callbacks.onModelStart()
      expect(mocks.markChatRead).not.toHaveBeenCalled()
      expect(mocks.setTyping).not.toHaveBeenCalled()
      callbacks.onTextChunk("got it")
      return {
        usage: {
          input_tokens: 10,
          output_tokens: 5,
          reasoning_tokens: 0,
          total_tokens: 15,
        },
      }
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(groupThreadPayload)

    expect(mocks.markChatRead).toHaveBeenCalledTimes(1)
    expect(mocks.markChatRead).toHaveBeenCalledWith(
      expect.objectContaining({ chatGuid: "any;+;35820e69c97c459992d29a334f412979" }),
      expect.any(AbortSignal),
    )
    expect(mocks.setTyping).toHaveBeenNthCalledWith(
      1,
      expect.objectContaining({ chatGuid: "any;+;35820e69c97c459992d29a334f412979" }),
      true,
      expect.any(AbortSignal),
    )
    expect(mocks.markChatRead.mock.invocationCallOrder[0]).toBeLessThan(mocks.sendText.mock.invocationCallOrder[0])
    expect(mocks.setTyping.mock.invocationCallOrder[0]).toBeLessThan(mocks.sendText.mock.invocationCallOrder[0])
  })

  it("treats group chat tool progress as reply commitment without sending tool-status text", async () => {
    mocks.runAgent.mockImplementationOnce(async (_messages: any, callbacks: any) => {
      callbacks.onModelStart()
      expect(mocks.markChatRead).not.toHaveBeenCalled()
      expect(mocks.setTyping).not.toHaveBeenCalled()

      callbacks.onToolStart("query_session", {})
      await flushAsyncWork()
      await flushAsyncWork()

      expect(mocks.sendText).not.toHaveBeenCalledWith(expect.objectContaining({
        text: "checking session history...",
      }))
      expect(mocks.markChatRead).toHaveBeenCalledTimes(1)
      expect(mocks.setTyping).toHaveBeenCalledWith(
        expect.objectContaining({ chatGuid: "any;+;35820e69c97c459992d29a334f412979" }),
        true,
        expect.any(AbortSignal),
      )

      callbacks.onTextChunk("got it")
      return {
        usage: {
          input_tokens: 10,
          output_tokens: 5,
          reasoning_tokens: 0,
          total_tokens: 15,
        },
      }
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(groupThreadPayload)

    const toolStatusCall = mocks.sendText.mock.calls.find((call: any[]) => call[0]?.text === "checking session history...")
    const finalReplyCall = mocks.sendText.mock.calls.find((call: any[]) => call[0]?.text === "got it")

    expect(toolStatusCall).toBeFalsy()
    expect(finalReplyCall).toBeTruthy()
    expect(mocks.markChatRead.mock.invocationCallOrder[0]).toBeLessThan(finalReplyCall[0].chat ? mocks.sendText.mock.invocationCallOrder[mocks.sendText.mock.calls.indexOf(finalReplyCall)] : Number.MAX_SAFE_INTEGER)
    expect(mocks.setTyping.mock.invocationCallOrder[0]).toBeLessThan(finalReplyCall[0].chat ? mocks.sendText.mock.invocationCallOrder[mocks.sendText.mock.calls.indexOf(finalReplyCall)] : Number.MAX_SAFE_INTEGER)
  })

  it("does not re-enable typing for suppressed tool status messages", async () => {
    mocks.runAgent.mockImplementationOnce(async (_messages: any, callbacks: any) => {
      callbacks.onModelStart()
      callbacks.onToolStart("query_session", {})
      await flushAsyncWork()
      await flushAsyncWork()

      const typingTrueCalls = mocks.setTyping.mock.calls.filter(
        (call: any[]) => call[1] === true,
      )
      expect(typingTrueCalls).toHaveLength(1)
      expect(mocks.sendText).not.toHaveBeenCalledWith(expect.objectContaining({
        text: "checking session history...",
      }))

      callbacks.onTextChunk("done")
      return {
        usage: {
          input_tokens: 10,
          output_tokens: 5,
          reasoning_tokens: 0,
          total_tokens: 15,
        },
      }
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(groupThreadPayload)
  })

  it("uses group chat identity rather than sender handle instability for group sessions", async () => {
    mocks.resolveContext.mockResolvedValueOnce({
      friend: {
        id: "group-uuid",
        name: "Consciousness TBD",
        externalIds: [],
        tenantMemberships: [],
        toolPreferences: {},
        notes: {},
        createdAt: "2026-01-01",
        updatedAt: "2026-01-01",
        schemaVersion: 1,
      },
      channel: {
        channel: "bluebubbles",
        availableIntegrations: [],
        supportsMarkdown: false,
        supportsStreaming: false,
        supportsRichCards: false,
        maxMessageLength: Infinity,
      },
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(groupThreadPayload)

    expect(mocks.resolverCtor).toHaveBeenCalledWith(
      expect.anything(),
      expect.objectContaining({
        provider: "imessage-handle",
        externalId: "group:any;+;35820e69c97c459992d29a334f412979",
        displayName: "Consciousness TBD",
        channel: "bluebubbles",
      }),
    )
    expect(mocks.sessionPath).toHaveBeenCalledWith(
      "group-uuid",
      "bluebubbles",
      "chat:any;+;35820e69c97c459992d29a334f412979",
    )
    expect(lastUserMessageContent()).toBe("owner@example.test: yay!")
    expect(firstRunAgentOptions().orientationFrame.source).toMatchObject({
      lane: "thread",
      threadId: "3E02B90F-D374-4381-BDD2-3572D3EB1195",
      defaultReplyTarget: "current_lane",
    })
    expect(mocks.sendText).toHaveBeenCalledWith(
      expect.objectContaining({
        chat: expect.objectContaining({
          chatGuid: "any;+;35820e69c97c459992d29a334f412979",
          displayName: "Consciousness TBD",
        }),
      }),
    )
  })

  it("returns explicit capture-only handling for read-only state changes", async () => {
    const bluebubbles = await import("../../../senses/bluebubbles")
    const runtimeDeps = {
      getAgentName: () => "testagent",
      recordMutation: mocks.recordMutation,
    } as any

    const readResult = await bluebubbles.handleBlueBubblesEvent(readPayload, runtimeDeps)

    expect(readResult).toEqual(expect.objectContaining({
      handled: true,
      notifiedAgent: false,
      reason: "mutation_state_only",
    }))
    expect(mocks.recordMutation).toHaveBeenCalledTimes(1)
    expect(mocks.runAgent).not.toHaveBeenCalled()
    expect(mocks.markChatRead).not.toHaveBeenCalled()
  })

  it("tells the daemon of a read receipt on a message this side sent one-to-one, without waiting on it (2026-11-26)", async () => {
    const bluebubbles = await import("../../../senses/bluebubbles")
    // The daemon never answers here, so the handler returning at all shows nothing waits on it.
    const letterSeen = vi.fn(() => new Promise<boolean>(() => {}))
    const sent = (guid: string, extra: Record<string, unknown> = {}) => ({ ...readPayload, data: { ...readPayload.data, guid, isFromMe: true, ...extra } })
    const runtimeDeps = { getAgentName: () => "testagent", recordMutation: mocks.recordMutation, letterSeen } as any
    expect(await bluebubbles.handleBlueBubblesEvent(sent("SEEN-1"), runtimeDeps)).toEqual(expect.objectContaining({ reason: "from_me", notifiedAgent: false }))
    expect(letterSeen).toHaveBeenCalledWith("testagent", "SEEN-1")
    // The person's own message being read, or a group chat, is no letter of ours.
    await bluebubbles.handleBlueBubblesEvent({ ...readPayload, data: { ...readPayload.data, guid: "SEEN-2" } }, runtimeDeps)
    await bluebubbles.handleBlueBubblesEvent(sent("SEEN-3", { chats: [{ guid: "iMessage;+;chat-group", style: 43, chatIdentifier: "chat-group", displayName: "Group" }] }), runtimeDeps)
    expect(letterSeen).toHaveBeenCalledTimes(1)
    // A daemon that can't be told only loses the "seen".
    const failing = vi.fn(async () => { throw new Error("daemon down") })
    expect(await bluebubbles.handleBlueBubblesEvent(sent("SEEN-4"), { ...runtimeDeps, letterSeen: failing })).toEqual(expect.objectContaining({ reason: "from_me" }))
    expect(failing).toHaveBeenCalledTimes(1)
    // By default it goes over the daemon socket, which tests never reach.
    expect(await bluebubbles.handleBlueBubblesEvent(sent("SEEN-5"), { getAgentName: () => "testagent", recordMutation: mocks.recordMutation } as any)).toEqual(expect.objectContaining({ reason: "from_me" }))
    // A delivery receipt on a sent message is no read.
    await bluebubbles.handleBlueBubblesEvent({ ...deliveryPayload, data: { ...deliveryPayload.data, guid: "SEEN-6", isFromMe: true } }, runtimeDeps)
    expect(letterSeen).toHaveBeenCalledTimes(1)
  })

  it("keeps unsend and delivery mutations capture-only", async () => {
    const bluebubbles = await import("../../../senses/bluebubbles")
    const runtimeDeps = {
      getAgentName: () => "testagent",
      recordMutation: mocks.recordMutation,
    } as any

    const results = await Promise.all([
      bluebubbles.handleBlueBubblesEvent(unsendPayload, runtimeDeps),
      bluebubbles.handleBlueBubblesEvent(deliveryPayload, runtimeDeps),
    ])

    for (const result of results) {
      expect(result).toEqual(expect.objectContaining({
        handled: true,
        notifiedAgent: false,
        reason: "mutation_state_only",
      }))
    }
    expect(mocks.recordMutation).toHaveBeenCalledTimes(2)
    expect(mocks.runAgent).not.toHaveBeenCalled()
    expect(mocks.handleInboundTurn).not.toHaveBeenCalled()
    expect(mocks.markChatRead).not.toHaveBeenCalled()
    expect(mocks.setTyping).not.toHaveBeenCalled()
    expect(mocks.sendText).not.toHaveBeenCalled()
  })

  it("returns explicit from-me handling without invoking the agent loop", async () => {
    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.handleBlueBubblesEvent(fromMePayload)

    expect(result).toEqual(
      expect.objectContaining({
        handled: true,
        notifiedAgent: false,
        reason: "from_me",
      }),
    )
    expect(mocks.runAgent).not.toHaveBeenCalled()
    expect(mocks.sendText).not.toHaveBeenCalled()
    expect(mocks.markChatRead).not.toHaveBeenCalled()
    expect(bluebubbles.getDiscoveredOwnHandles()).toEqual([])
  })

  it.each([
    ["missing", undefined],
    ["malformed", "false"],
  ])("keeps a trusted 1:1 peer with %s direction audit-only before cancellation authority exists", async (_label, isFromMe) => {
    const tempAgentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(tempAgentRoot)
    const payload = {
      ...dmThreadPayload,
      data: {
        ...dmThreadPayload.data,
        guid: `DM-UNKNOWN-DIRECTION-${_label}`,
        isFromMe,
      },
    }

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.handleBlueBubblesEvent(payload)

    expect(result).toEqual(expect.objectContaining({
      handled: true,
      notifiedAgent: false,
      reason: "ignored",
    }))
    expect(mocks.writeSemanticCapture).not.toHaveBeenCalled()
    expect(mocks.semanticCaptures.size).toBe(0)
    expect(mocks.handleInboundTurn).not.toHaveBeenCalled()
    expect(mocks.runAgent).not.toHaveBeenCalled()
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_direction_unobserved",
      meta: expect.objectContaining({
        messageGuid: `DM-UNKNOWN-DIRECTION-${_label}`,
        source: "webhook",
      }),
    }))

    const { listRecordedBlueBubblesInbound } = await import("../../../senses/bluebubbles/inbound-log")
    expect(listRecordedBlueBubblesInbound("testagent")).toEqual([
      expect.objectContaining({
        messageGuid: `DM-UNKNOWN-DIRECTION-${_label}`,
        fromMe: null,
        source: "webhook",
      }),
    ])
  })

  it("keeps a group message with unobserved direction audit-only before self-handle policy", async () => {
    const payload = {
      ...groupThreadPayload,
      data: {
        ...groupThreadPayload.data,
        guid: "GROUP-UNKNOWN-DIRECTION",
        isFromMe: null,
      },
    }

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.handleBlueBubblesEvent(payload)

    expect(result).toEqual(expect.objectContaining({
      handled: true,
      notifiedAgent: false,
      reason: "ignored",
    }))
    expect(mocks.writeSemanticCapture).not.toHaveBeenCalled()
    expect(mocks.handleInboundTurn).not.toHaveBeenCalled()
  })

  it("discovers own handles from group-chat from-me echoes only", async () => {
    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.handleBlueBubblesEvent({
      ...groupThreadPayload,
      data: {
        ...groupThreadPayload.data,
        guid: "GROUP-FROM-ME-DISCOVERY",
        isFromMe: true,
        handle: { address: "+1 (415) 555-0000" },
      },
    })

    expect(result).toEqual(
      expect.objectContaining({
        handled: true,
        notifiedAgent: false,
        reason: "from_me",
      }),
    )
    expect(bluebubbles.getDiscoveredOwnHandles()).toEqual(["+14155550000"])
    expect(mocks.runAgent).not.toHaveBeenCalled()
  })

  it("filters group echoes whose sender matches an agent-owned handle (isFromMe missing/false)", async () => {
    // Reproduces "Slugger talking to himself" — BlueBubbles re-broadcasts the
    // agent's own group-chat outbound message back through the webhook with
    // isFromMe:false, and without a fallback identity check the agent ingests
    // it as inbound and replies to itself.
    mocks.getBlueBubblesConfig.mockReturnValueOnce({
      serverUrl: "http://bluebubbles.local",
      password: "secret-token",
      accountId: "default",
      ownHandles: ["+14155550000"],
    })

    const groupEchoPayload = {
      ...groupThreadPayload,
      data: {
        ...groupThreadPayload.data,
        guid: "ECHO-GROUP-AAAA-BBBB-CCCC",
        isFromMe: false, // <-- the bug: BB lost the flag on echo
        handle: { address: "+1 (415) 555-0000" }, // sender is the agent itself, just normalized differently
      },
    }

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.handleBlueBubblesEvent(groupEchoPayload)

    expect(result).toEqual(
      expect.objectContaining({ handled: true, notifiedAgent: false, reason: "from_me" }),
    )
    expect(mocks.runAgent).not.toHaveBeenCalled()
    expect(mocks.sendText).not.toHaveBeenCalled()
  })

  it("does not filter a real DM when stale ownHandles contains the friend's handle", async () => {
    mocks.getBlueBubblesConfig.mockReturnValue({
      serverUrl: "http://bluebubbles.local",
      password: "secret-token",
      accountId: "default",
      ownHandles: ["owner@example.test"],
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.handleBlueBubblesEvent(dmThreadPayload)

    expect(result).toEqual(expect.objectContaining({ handled: true, notifiedAgent: true }))
    expect(result.reason).not.toBe("from_me")
    expect(mocks.handleInboundTurn).toHaveBeenCalledTimes(1)
    expect(mocks.runAgent).toHaveBeenCalled()
  })

  it("does not filter a group message when stale ownHandles contains a known non-self friend", async () => {
    mocks.getBlueBubblesConfig.mockReturnValue({
      serverUrl: "http://bluebubbles.local",
      password: "secret-token",
      accountId: "default",
      ownHandles: ["owner@example.test"],
    })
    mocks.findByExternalId.mockResolvedValueOnce({
      ...defaultFriendContext.friend,
      id: "ari-friend-id",
      name: "Ari",
      kind: "human",
      externalIds: [{ provider: "imessage-handle", externalId: "owner@example.test", linkedAt: "2026-04-28T19:51:15.766Z" }],
    })

    const payload = {
      ...groupThreadPayload,
      data: {
        ...groupThreadPayload.data,
        guid: "GROUP-KNOWN-FRIEND-NOT-SELF",
        isFromMe: false,
        handle: { address: "owner@example.test" },
      },
    }

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.handleBlueBubblesEvent(payload)

    expect(result).toEqual(expect.objectContaining({ handled: true, notifiedAgent: true }))
    expect(result.reason).not.toBe("from_me")
    expect(mocks.handleInboundTurn).toHaveBeenCalledTimes(1)
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_self_handle_bypassed_known_friend",
      meta: expect.objectContaining({ senderExternalId: "owner@example.test", friendId: "ari-friend-id" }),
    }))
  })

  it("does not filter a group message when stale ownHandles contains a known non-self agent", async () => {
    mocks.getAgentName.mockReturnValue("slugger")
    mocks.getBlueBubblesConfig.mockReturnValue({
      serverUrl: "http://bluebubbles.local",
      password: "secret-token",
      accountId: "default",
      ownHandles: ["other-agent@ouro.bot"],
    })
    mocks.findByExternalId.mockResolvedValueOnce({
      ...defaultFriendContext.friend,
      id: "other-agent-id",
      name: "Other Agent",
      kind: "agent",
      agentMeta: { bundleName: "other-agent", familiarity: 1, sharedMissions: [], outcomes: [] },
      externalIds: [{ provider: "imessage-handle", externalId: "other-agent@ouro.bot", linkedAt: "2026-04-28T19:51:15.766Z" }],
    })

    const payload = {
      ...groupThreadPayload,
      data: {
        ...groupThreadPayload.data,
        guid: "GROUP-KNOWN-AGENT-NOT-SELF",
        isFromMe: false,
        handle: { address: "other-agent@ouro.bot" },
      },
    }

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.handleBlueBubblesEvent(payload)

    expect(result).toEqual(expect.objectContaining({ handled: true, notifiedAgent: true }))
    expect(result.reason).not.toBe("from_me")
    expect(mocks.handleInboundTurn).toHaveBeenCalledTimes(1)
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_self_handle_bypassed_known_friend",
      meta: expect.objectContaining({ senderExternalId: "other-agent@ouro.bot", friendId: "other-agent-id" }),
    }))
  })

  it("still filters a group echo when the matching friend record is the agent itself", async () => {
    mocks.getAgentName.mockReturnValue("slugger")
    mocks.getBlueBubblesConfig.mockReturnValue({
      serverUrl: "http://bluebubbles.local",
      password: "secret-token",
      accountId: "default",
      ownHandles: ["slugger@ouro.bot"],
    })
    mocks.findByExternalId.mockResolvedValueOnce({
      ...defaultFriendContext.friend,
      id: "slugger-self-id",
      name: "Runtime Self",
      kind: "agent",
      agentMeta: { bundleName: "slugger", familiarity: 1, sharedMissions: [], outcomes: [] },
      externalIds: [{ provider: "imessage-handle", externalId: "slugger@ouro.bot", linkedAt: "2026-04-28T19:51:15.766Z" }],
    })

    const payload = {
      ...groupThreadPayload,
      data: {
        ...groupThreadPayload.data,
        guid: "GROUP-SELF-FRIEND-STILL-FILTERED",
        isFromMe: false,
        handle: { address: "slugger@ouro.bot" },
      },
    }

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.handleBlueBubblesEvent(payload)

    expect(result).toEqual(expect.objectContaining({ handled: true, notifiedAgent: false, reason: "from_me" }))
    expect(mocks.handleInboundTurn).not.toHaveBeenCalled()
  })

  it("keeps filtering likely group self-echoes when known-friend lookup throws", async () => {
    mocks.getBlueBubblesConfig.mockReturnValue({
      serverUrl: "http://bluebubbles.local",
      password: "secret-token",
      accountId: "default",
      ownHandles: ["slugger@ouro.bot"],
    })
    mocks.findByExternalId.mockRejectedValueOnce(new Error("friend store unavailable"))

    const payload = {
      ...groupThreadPayload,
      data: {
        ...groupThreadPayload.data,
        guid: "GROUP-FRIEND-LOOKUP-FAILED-FILTER",
        isFromMe: false,
        handle: { address: "slugger@ouro.bot" },
      },
    }

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.handleBlueBubblesEvent(payload)

    expect(result).toEqual(expect.objectContaining({ handled: true, notifiedAgent: false, reason: "from_me" }))
    expect(mocks.handleInboundTurn).not.toHaveBeenCalled()
  })

  it("does NOT filter when the sender is a real friend whose handle is unrelated to the agent's own handles", async () => {
    mocks.getBlueBubblesConfig.mockReturnValue({
      serverUrl: "http://bluebubbles.local",
      password: "secret-token",
      accountId: "default",
      ownHandles: ["+14155550000"],
    })

    // dmThreadPayload's sender is owner@example.test — should still flow through
    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.handleBlueBubblesEvent(dmThreadPayload)
    expect(result.reason).not.toBe("from_me")
  })

  it("stops typing even when the agent turn throws before a final answer is sent", async () => {
    mocks.runAgent.mockImplementationOnce(async (_messages, callbacks) => {
      callbacks.onModelStart()
      callbacks.onError(new Error("turn blew up"), "terminal")
      throw new Error("turn blew up")
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    await expect(bluebubbles.handleBlueBubblesEvent(dmThreadPayload)).rejects.toThrow("turn blew up")

    expect(mocks.setTyping).toHaveBeenNthCalledWith(1, expect.objectContaining({ chatGuid: "any;-;owner@example.test" }), true, expect.any(AbortSignal))
    expect(mocks.sendText).not.toHaveBeenCalled()
    expect(mocks.editMessage).not.toHaveBeenCalled()
    expect(mocks.setTyping).toHaveBeenNthCalledWith(2, expect.objectContaining({ chatGuid: "any;-;owner@example.test" }), false, expect.any(AbortSignal))
  })

  it("gates queued activity and both buffered-send paths before transport", async () => {
    const bluebubbles = await import("../../../senses/bluebubbles")
    const admitOutbound = vi.fn().mockResolvedValue(false)
    const chat = {
      chatIdentifier: "ari@example.test",
      isGroup: false,
      sessionKey: "chat_identifier:ari@example.test",
      sendTarget: { kind: "chat_identifier" as const, value: "ari@example.test" },
      participantHandles: [],
    }
    const callbacks = bluebubbles.createBlueBubblesCallbacks(
      {
        markChatRead: mocks.markChatRead,
        setTyping: mocks.setTyping,
        sendText: mocks.sendText,
      } as any,
      chat,
      { getReplyToMessageGuid: () => undefined } as any,
      false,
      undefined,
      { admitOutbound },
    )

    callbacks.onModelStart()
    callbacks.onTextChunk("blocked speak")
    await callbacks.flushNow()
    callbacks.onTextChunk("blocked settle")
    await callbacks.flush()
    await callbacks.finish()

    expect(admitOutbound).toHaveBeenCalled()
    expect(mocks.markChatRead).not.toHaveBeenCalled()
    expect(mocks.sendText).not.toHaveBeenCalled()

    const staleCallbacks = bluebubbles.createBlueBubblesCallbacks(
      {
        markChatRead: mocks.markChatRead,
        setTyping: mocks.setTyping,
        sendText: mocks.sendText,
      } as any,
      chat,
      { getReplyToMessageGuid: () => undefined } as any,
      false,
      undefined,
      {
        admitOutbound: vi.fn().mockResolvedValue(true),
        isOutboundCurrent: () => false,
      },
    )
    staleCallbacks.onModelStart()
    staleCallbacks.onTextChunk("stale speak")
    await staleCallbacks.flushNow()
    staleCallbacks.onTextChunk("stale settle")
    await staleCallbacks.flush()
    await staleCallbacks.finish()

    expect(mocks.markChatRead).not.toHaveBeenCalled()
    expect(mocks.sendText).not.toHaveBeenCalled()
  })

  it("aborts a timed-out typing stop before a newer turn can start typing", async () => {
    vi.useFakeTimers()
    const bluebubbles = await import("../../../senses/bluebubbles")
    const chat = {
      chatGuid: "any;-;owner@example.test",
      chatIdentifier: "owner@example.test",
      isGroup: false,
      sessionKey: "chat:any;-;owner@example.test",
      sendTarget: { kind: "chat_guid" as const, value: "any;-;owner@example.test" },
      participantHandles: [],
    }
    const effects: string[] = []
    let staleStopSignal: AbortSignal | undefined
    let releaseStaleStop = (): void => undefined
    let typingCall = 0
    const client = {
      markChatRead: vi.fn().mockResolvedValue(undefined),
      sendText: vi.fn().mockResolvedValue({ messageGuid: "sent-guid" }),
      setTyping: vi.fn((_chat: unknown, active: boolean, signal?: AbortSignal) => {
        typingCall += 1
        if (typingCall === 1) {
          effects.push("A:true")
          return Promise.resolve()
        }
        if (typingCall === 2) {
          staleStopSignal = signal
          return new Promise<void>((resolve, reject) => {
            releaseStaleStop = () => {
              if (!signal?.aborted) effects.push("A:false:late")
              resolve()
            }
            signal?.addEventListener("abort", () => reject(signal.reason), { once: true })
          })
        }
        if (typingCall === 3) {
          effects.push("A:false:fallback")
          return Promise.resolve()
        }
        effects.push("B:true")
        return Promise.resolve()
      }),
    }
    const replyTarget = { getReplyToMessageGuid: () => undefined } as any
    const first = bluebubbles.createBlueBubblesCallbacks(client as any, chat, replyTarget, false)

    first.onModelStart()
    await flushAsyncWork()
    const firstFinish = first.finish({ timeoutMs: 10 })
    await vi.advanceTimersByTimeAsync(10)
    await firstFinish

    const second = bluebubbles.createBlueBubblesCallbacks(client as any, chat, replyTarget, false)
    second.onModelStart()
    await flushAsyncWork()
    releaseStaleStop()
    await flushAsyncWork()

    expect(staleStopSignal).toBeInstanceOf(AbortSignal)
    expect(staleStopSignal?.aborted).toBe(true)
    expect(effects).toEqual(["A:true", "A:false:fallback", "B:true"])
    second.cancelOutbound("superseded")
  })

  it("covers null-coordinate callback metadata, duplicate suppression, and signal forwarding", async () => {
    const bluebubbles = await import("../../../senses/bluebubbles")
    const chat = {
      chatIdentifier: "ari@example.test",
      isGroup: false,
      sessionKey: "chat_identifier:ari@example.test",
      sendTarget: { kind: "chat_identifier" as const, value: "ari@example.test" },
      participantHandles: [],
    }
    const callbacks = bluebubbles.createBlueBubblesCallbacks(
      {
        markChatRead: mocks.markChatRead,
        setTyping: mocks.setTyping,
        sendText: mocks.sendText,
      } as any,
      chat,
      { getReplyToMessageGuid: () => undefined } as any,
      false,
      undefined,
      { enableActivitySignals: false },
    )

    callbacks.onModelStart()
    callbacks.onTextChunk("<think>private speak</think>")
    await callbacks.flushNow()
    callbacks.onTextChunk("[surfaced from inner dialog] private settle")
    await callbacks.flush()

    callbacks.onTextChunk("a sufficiently distinct outward answer for speak delivery")
    await callbacks.flushNow()
    callbacks.onTextChunk("a sufficiently distinct outward answer for speak delivery")
    await callbacks.flushNow()

    const signal = new AbortController().signal
    callbacks.onTextChunk("another sufficiently distinct outward answer for settle delivery")
    await callbacks.flush({ signal })
    callbacks.onTextChunk("another sufficiently distinct outward answer for settle delivery")
    await callbacks.flush()

    callbacks.cancelOutbound("superseded")
    await callbacks.flush()
    await callbacks.finish()

    expect(mocks.sendText).toHaveBeenCalledWith(expect.objectContaining({ signal }))
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "bluebubbles.duplicate_outward_suppressed",
      meta: expect.objectContaining({ chatGuid: null }),
    }))
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_outbound_closed",
      meta: expect.objectContaining({ chatGuid: null, reason: "superseded" }),
    }))
  })

  it("suppresses a duplicate durable final-send reservation before transport invocation", async () => {
    const agentRoot = makeTempDir()
    const idempotencyKey = "bluebubbles-inbound-reply:durable-callback-duplicate"
    const chat = {
      chatGuid: "any;-;owner@example.test",
      chatIdentifier: "owner@example.test",
      isGroup: false,
      sessionKey: "chat:any;-;owner@example.test",
      sendTarget: { kind: "chat_guid" as const, value: "any;-;owner@example.test" },
      participantHandles: [],
    }
    const attachment = {
      serverUrl: "http://bluebubbles.local",
      accountId: "default",
    }
    const { reserveBlueBubblesOutbound } = await import("../../../senses/bluebubbles/outbound-state")
    reserveBlueBubblesOutbound({
      agentRoot,
      idempotencyKey,
      chat,
      attachment,
      text: "one final answer",
      tempGuid: "first-temp-guid",
    })
    mocks.sendText.mockClear()
    const bluebubbles = await import("../../../senses/bluebubbles")
    const { BlueBubblesSendError } = await import("../../../senses/bluebubbles/client")
    const callbacks = bluebubbles.createBlueBubblesCallbacks(
      {
        markChatRead: mocks.markChatRead,
        setTyping: mocks.setTyping,
        sendText: async (params: any) => {
          if (params.beforeTransportInvocation?.() === false) {
            throw new BlueBubblesSendError({
              message: "BlueBubbles send was not admitted at the transport boundary.",
              httpStatus: null,
              errorCode: "admission_denied",
              transportInvoked: false,
            })
          }
          params.onTransportInvocation?.()
          return mocks.sendText(params)
        },
      } as any,
      chat,
      { getReplyToMessageGuid: () => undefined } as any,
      false,
      undefined,
      { durableOutbound: { agentRoot, idempotencyKey, attachment } },
    )

    callbacks.onTextChunk("one final answer")
    await expect(callbacks.flush()).resolves.toEqual({
      status: "not_invoked",
      reason: "durable_duplicate",
    })
    expect(mocks.sendText).not.toHaveBeenCalled()
  })

  it("propagates direct callback transport failure when no durable boundary was requested", async () => {
    const bluebubbles = await import("../../../senses/bluebubbles")
    const transportFailure = new Error("direct callback transport unavailable")
    mocks.sendText.mockRejectedValueOnce(transportFailure)
    const callbacks = bluebubbles.createBlueBubblesCallbacks(
      {
        markChatRead: mocks.markChatRead,
        setTyping: mocks.setTyping,
        sendText: mocks.sendText,
      } as any,
      {
        chatGuid: "any;-;owner@example.test",
        chatIdentifier: "owner@example.test",
        isGroup: false,
        sessionKey: "chat:any;-;owner@example.test",
        sendTarget: { kind: "chat_guid", value: "any;-;owner@example.test" },
        participantHandles: [],
      },
      { getReplyToMessageGuid: () => undefined } as any,
      false,
    )

    callbacks.onTextChunk("direct final answer")
    await expect(callbacks.flush()).rejects.toBe(transportFailure)
    expect(mocks.emitNervesEvent).not.toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_outbound_state_error",
    }))
  })

  it("records accepted durable transport when BlueBubbles omits its message GUID", async () => {
    const agentRoot = makeTempDir()
    const idempotencyKey = "bluebubbles-inbound-reply:accepted-without-guid"
    const chat = {
      chatGuid: "any;-;owner@example.test",
      chatIdentifier: "owner@example.test",
      isGroup: false,
      sessionKey: "chat:any;-;owner@example.test",
      sendTarget: { kind: "chat_guid" as const, value: "any;-;owner@example.test" },
      participantHandles: [],
    }
    const bluebubbles = await import("../../../senses/bluebubbles")
    const outbound = await import("../../../senses/bluebubbles/outbound-state")
    const { BlueBubblesSendError } = await import("../../../senses/bluebubbles/client")
    mocks.sendText.mockResolvedValueOnce({ messageGuid: undefined })
    const callbacks = bluebubbles.createBlueBubblesCallbacks(
      {
        markChatRead: mocks.markChatRead,
        setTyping: mocks.setTyping,
        sendText: async (params: any) => {
          if (params.beforeTransportInvocation?.() === false) {
            throw new BlueBubblesSendError({
              message: "BlueBubbles send was not admitted at the transport boundary.",
              httpStatus: null,
              errorCode: "admission_denied",
              transportInvoked: false,
            })
          }
          params.onTransportInvocation?.()
          return mocks.sendText(params)
        },
      } as any,
      chat,
      { getReplyToMessageGuid: () => undefined } as any,
      false,
      undefined,
      {
        durableOutbound: {
          agentRoot,
          idempotencyKey,
          attachment: {
            serverUrl: "http://bluebubbles.local",
            accountId: "default",
          },
        },
      },
    )

    callbacks.onTextChunk("accepted without a returned GUID")
    await expect(callbacks.flush()).resolves.toEqual({ status: "accepted" })
    const record = outbound.readBlueBubblesOutboundRecordByIdempotencyKey(
      agentRoot,
      idempotencyKey,
    )
    expect(record).toEqual(expect.objectContaining({ status: "accepted" }))
    expect(record).not.toHaveProperty("messageGuid")
  })

  it("preserves accepted delivery and canonical projection when its state update fails", async () => {
    const agentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(agentRoot)
    const capture = await makeStoredSemanticCapture(dmTopLevelPayload)
    const outbound = await import("../../../senses/bluebubbles/outbound-state")
    const idempotencyKey = `bluebubbles-inbound-reply:${capture.keyHash}`
    vi.spyOn(Date, "now").mockReturnValue(1772946889999)
    mocks.sendText.mockImplementationOnce(async () => {
      const record = outbound.readBlueBubblesOutboundRecordByIdempotencyKey(
        agentRoot,
        idempotencyKey,
      )
      if (!record) throw new Error("expected durable outbound reservation")
      const finalPath = outbound.blueBubblesOutboundRecordPath(agentRoot, record.recordId)
      fs.mkdirSync(`${finalPath}.tmp-${process.pid}-${Date.now()}`)
      return { messageGuid: "accepted-before-state-failure" }
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)

    expect(result).toEqual(expect.objectContaining({ handled: true, notifiedAgent: true }))
    expect(mocks.postTurnPersist).toHaveBeenCalledTimes(1)
    expect(mocks.writeSemanticHandled).toHaveBeenCalledWith(
      "testagent",
      expect.objectContaining({ outcome: "message_completed" }),
    )
    expect(outbound.readBlueBubblesOutboundRecordByIdempotencyKey(agentRoot, idempotencyKey))
      .toEqual(expect.objectContaining({ status: "reserved" }))
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      level: "error",
      event: "senses.bluebubbles_outbound_state_error",
      meta: expect.objectContaining({
        recordId: expect.any(String),
        reason: expect.stringContaining("EISDIR"),
      }),
    }))
  })

  it("closes a post-admission race at the synchronous transport boundary", async () => {
    const bluebubbles = await import("../../../senses/bluebubbles")
    const latestTurns = await import("../../../senses/bluebubbles/latest-turn")
    const { BlueBubblesSendError } = await import("../../../senses/bluebubbles/client")
    const chat = {
      chatGuid: "any;-;owner@example.test",
      chatIdentifier: "owner@example.test",
      isGroup: false,
      sessionKey: "chat:any;-;owner@example.test",
      sendTarget: { kind: "chat_guid" as const, value: "any;-;owner@example.test" },
      participantHandles: [],
    }
    const olderReservation = latestTurns.reserveObservation({
      chatGuid: chat.chatGuid,
      chatIdentifier: chat.chatIdentifier,
    })
    const promotion = latestTurns.promote(olderReservation, {
      chatGuid: chat.chatGuid,
      chatIdentifier: chat.chatIdentifier,
    })
    if (promotion.status !== "promoted") throw new Error("expected older turn promotion")
    let newerCapability: ReturnType<typeof latestTurns.promote> | undefined
    let transportInvoked = false
    const client = {
      sendText: vi.fn(async (params: any) => {
        // Models the route-resolution await inside the real client: B is
        // observed after A's initial async admission, but before fetch.
        const newerReservation = latestTurns.reserveObservation({
          chatGuid: chat.chatGuid,
          chatIdentifier: chat.chatIdentifier,
        })
        if (params.beforeTransportInvocation && !params.beforeTransportInvocation()) {
          newerCapability = latestTurns.promote(newerReservation, {
            chatGuid: chat.chatGuid,
            chatIdentifier: chat.chatIdentifier,
          })
          throw new BlueBubblesSendError({
            message: "BlueBubbles send was not admitted at the transport boundary.",
            httpStatus: null,
            errorCode: "admission_denied",
            transportInvoked: false,
          })
        }
        transportInvoked = true
        params.onTransportInvocation?.()
        return { messageGuid: "stale-send-guid" }
      }),
    }
    const callbacks = bluebubbles.createBlueBubblesCallbacks(
      client as any,
      chat,
      { getReplyToMessageGuid: () => undefined } as any,
      false,
      undefined,
      {
        admitOutbound: () => latestTurns.awaitDeliveryAdmission(promotion.capability),
        isOutboundCurrent: () => latestTurns.isCurrent(promotion.capability),
        isOutboundAdmittedNow: () => latestTurns.isDeliveryAdmittedNow(promotion.capability),
      },
    )

    callbacks.onTextChunk("stale answer that must not cross the boundary")
    await expect(callbacks.flush()).resolves.toEqual({
      status: "not_invoked",
      reason: "not_current",
    })
    expect(client.sendText).toHaveBeenCalledTimes(1)
    expect(transportInvoked).toBe(false)

    if (newerCapability?.status === "promoted") latestTurns.finish(newerCapability.capability)
    latestTurns.finish(promotion.capability)
  })

  it("retries a final boundary denial when the newer observation settles without promotion", async () => {
    const bluebubbles = await import("../../../senses/bluebubbles")
    const latestTurns = await import("../../../senses/bluebubbles/latest-turn")
    const outbound = await import("../../../senses/bluebubbles/outbound-state")
    const { BlueBubblesSendError } = await import("../../../senses/bluebubbles/client")
    const agentRoot = makeTempDir()
    const idempotencyKey = "bluebubbles-inbound-reply:temporary-fence-retry"
    const chat = {
      chatGuid: "any;-;owner@example.test",
      chatIdentifier: "owner@example.test",
      isGroup: false,
      sessionKey: "chat:any;-;owner@example.test",
      sendTarget: { kind: "chat_guid" as const, value: "any;-;owner@example.test" },
      participantHandles: [],
    }
    const olderReservation = latestTurns.reserveObservation({
      chatGuid: chat.chatGuid,
      chatIdentifier: chat.chatIdentifier,
    })
    const promotion = latestTurns.promote(olderReservation, chat)
    if (promotion.status !== "promoted") throw new Error("expected older turn promotion")
    let attempt = 0
    let transportInvocations = 0
    const client = {
      sendText: vi.fn(async (params: any) => {
        attempt += 1
        if (attempt === 1) {
          const noOpReservation = latestTurns.reserveObservation({
            chatGuid: chat.chatGuid,
            chatIdentifier: chat.chatIdentifier,
          })
          if (params.beforeTransportInvocation && !params.beforeTransportInvocation()) {
            expect(outbound.readBlueBubblesOutboundRecordByIdempotencyKey(
              agentRoot,
              idempotencyKey,
            )).toBeNull()
            latestTurns.clearPending(noOpReservation)
            throw new BlueBubblesSendError({
              message: "temporary boundary fence",
              httpStatus: null,
              errorCode: "admission_denied",
              transportInvoked: false,
            })
          }
        }
        if (params.beforeTransportInvocation && !params.beforeTransportInvocation()) {
          throw new Error("second boundary unexpectedly denied")
        }
        transportInvocations += 1
        params.onTransportInvocation?.()
        return { messageGuid: "retried-current-send" }
      }),
    }
    const callbacks = bluebubbles.createBlueBubblesCallbacks(
      client as any,
      chat,
      { getReplyToMessageGuid: () => undefined } as any,
      false,
      undefined,
      {
        admitOutbound: () => latestTurns.awaitDeliveryAdmission(promotion.capability),
        isOutboundCurrent: () => latestTurns.isCurrent(promotion.capability),
        isOutboundAdmittedNow: () => latestTurns.isDeliveryAdmittedNow(promotion.capability),
        durableOutbound: {
          agentRoot,
          idempotencyKey,
          attachment: { serverUrl: "http://bluebubbles.local", accountId: "default" },
        },
      },
    )

    callbacks.onTextChunk("answer remains current after a no-op observation")
    await expect(callbacks.flush()).resolves.toEqual({ status: "accepted" })
    expect(client.sendText).toHaveBeenCalledTimes(2)
    expect(transportInvocations).toBe(1)
    expect(outbound.readBlueBubblesOutboundRecordByIdempotencyKey(agentRoot, idempotencyKey))
      .toEqual(expect.objectContaining({ status: "accepted" }))
    latestTurns.finish(promotion.capability)
  })

  it("reuses one durable reservation when a pre-invocation client retry follows admission", async () => {
    const bluebubbles = await import("../../../senses/bluebubbles")
    const outbound = await import("../../../senses/bluebubbles/outbound-state")
    const { BlueBubblesSendError } = await import("../../../senses/bluebubbles/client")
    const agentRoot = makeTempDir()
    const idempotencyKey = "bluebubbles-inbound-reply:admitted-client-retry"
    let attempt = 0
    const client = {
      sendText: vi.fn(async (params: any) => {
        attempt += 1
        expect(params.beforeTransportInvocation?.()).toBe(true)
        if (attempt === 1) {
          expect(outbound.readBlueBubblesOutboundRecordByIdempotencyKey(
            agentRoot,
            idempotencyKey,
          )).toEqual(expect.objectContaining({ status: "reserved" }))
          throw new BlueBubblesSendError({
            message: "synthetic pre-invocation retry",
            httpStatus: null,
            errorCode: "admission_denied",
            transportInvoked: false,
          })
        }
        params.onTransportInvocation?.()
        return { messageGuid: "accepted-after-client-retry" }
      }),
    }
    const callbacks = bluebubbles.createBlueBubblesCallbacks(
      client as any,
      {
        chatGuid: "any;-;owner@example.test",
        chatIdentifier: "owner@example.test",
        isGroup: false,
        sessionKey: "chat:any;-;owner@example.test",
        sendTarget: { kind: "chat_guid", value: "any;-;owner@example.test" },
        participantHandles: [],
      },
      { getReplyToMessageGuid: () => undefined } as any,
      false,
      undefined,
      {
        durableOutbound: {
          agentRoot,
          idempotencyKey,
          attachment: { serverUrl: "http://bluebubbles.local", accountId: "default" },
        },
      },
    )

    callbacks.onTextChunk("retry one admitted durable send")
    await expect(callbacks.flush()).resolves.toEqual({ status: "accepted" })
    expect(client.sendText).toHaveBeenCalledTimes(2)
    expect(outbound.readBlueBubblesOutboundRecordByIdempotencyKey(agentRoot, idempotencyKey))
      .toEqual(expect.objectContaining({
        status: "accepted",
        messageGuid: "accepted-after-client-retry",
      }))
  })

  it("reports mark-read failures against identifier-only callback coordinates", async () => {
    mocks.markChatRead.mockRejectedValueOnce(new Error("read unavailable"))
    const bluebubbles = await import("../../../senses/bluebubbles")
    const callbacks = bluebubbles.createBlueBubblesCallbacks(
      {
        markChatRead: mocks.markChatRead,
        setTyping: mocks.setTyping,
        sendText: mocks.sendText,
      } as any,
      {
        chatIdentifier: "ari@example.test",
        isGroup: false,
        sessionKey: "chat_identifier:ari@example.test",
        sendTarget: { kind: "chat_identifier" as const, value: "ari@example.test" },
        participantHandles: [],
      },
      { getReplyToMessageGuid: () => undefined } as any,
      false,
      undefined,
      {},
    )

    callbacks.onModelStart()
    await callbacks.finish()

    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_mark_read_error",
      meta: { chatGuid: null, reason: "read unavailable" },
    }))
  })

  it("runs identifier-only follow-ups only after the identifier is proved against a GUID", async () => {
    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(identifierBindingPayload)
    mocks.sendText.mockClear()
    await bluebubbles.handleBlueBubblesEvent(identifierOnlyPayload)

    expect(mocks.sendText).toHaveBeenCalledWith(
      expect.objectContaining({
        chat: expect.objectContaining({
          chatGuid: "any;-;identifier-bound-chat",
          chatIdentifier: "+1 (973) 508-0289",
        }),
      }),
    )
  })

  it("blocks internal meta final text when only chat identifier routing is present", async () => {
    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(identifierBindingPayload)
    mocks.sendText.mockClear()
    mocks.emitNervesEvent.mockClear()
    mocks.runAgent.mockImplementationOnce(async (_messages: any, callbacks: any) => {
      callbacks.onModelStart()
      callbacks.onTextChunk("[surfaced from inner dialog] heartbeat check-in")
      return {
        usage: { input_tokens: 1, output_tokens: 1, reasoning_tokens: 0, total_tokens: 2 },
      }
    })

    await bluebubbles.handleBlueBubblesEvent(identifierOnlyPayload)

    expect(mocks.sendText).not.toHaveBeenCalled()
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(
      expect.objectContaining({
        event: "senses.bluebubbles_meta_blocked",
        meta: expect.objectContaining({
          site: "flush",
          chatGuid: "any;-;identifier-bound-chat",
        }),
      }),
    )
  })

  it("blocks internal meta speak flushes when only chat identifier routing is present", async () => {
    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(identifierBindingPayload)
    mocks.sendText.mockClear()
    mocks.emitNervesEvent.mockClear()
    mocks.runAgent.mockImplementationOnce(async (_messages: any, callbacks: any) => {
      callbacks.onModelStart()
      callbacks.onTextChunk("<think>private scratch</think>")
      await callbacks.flushNow()
      return {
        usage: { input_tokens: 1, output_tokens: 1, reasoning_tokens: 0, total_tokens: 2 },
      }
    })

    await bluebubbles.handleBlueBubblesEvent(identifierOnlyPayload)

    expect(mocks.sendText).not.toHaveBeenCalled()
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(
      expect.objectContaining({
        event: "senses.bluebubbles_meta_blocked",
        meta: expect.objectContaining({
          site: "flushNow",
          chatGuid: "any;-;identifier-bound-chat",
        }),
      }),
    )
  })

  it("refuses a speak into the letters chat before it is reserved or counted as seen (2026-11-26)", async () => {
    const agentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(agentRoot)
    const { writeAnsweringHandle } = await import("../../../heart/letters/answering")
    writeAnsweringHandle(path.join(agentRoot, "state", "letters"), "friend-uuid", "owner@example.test")
    let refused: unknown
    mocks.runAgent.mockImplementationOnce(async (_messages: any, callbacks: any) => {
      callbacks.onModelStart()
      callbacks.onTextChunk("About L7: pick 2")
      refused = await callbacks.flushNow().catch((error: unknown) => error)
      return { usage: { input_tokens: 1, output_tokens: 1, reasoning_tokens: 0, total_tokens: 2 } }
    })
    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)
    expect(refused).toMatchObject({ name: "BlueBubblesSendError", errorCode: "letter_guard" })
    expect(mocks.sendText).not.toHaveBeenCalledWith(expect.objectContaining({ text: "About L7: pick 2" }))
  })

  it("reuses existing session state and allows callback lifecycle hooks to no-op safely", async () => {
    mocks.loadSession.mockReturnValueOnce({
      messages: [{ role: "system", content: "existing prompt" }],
    })
    mocks.runAgent.mockImplementationOnce(async (_messages: any, callbacks: any, _channel: any, _signal: any, options: any) => {
      callbacks.onModelStart()
      callbacks.onModelStreamStart()
      callbacks.onReasoningChunk("thinking")
      callbacks.onToolStart("query_session", {})
      callbacks.onToolEnd("query_session", "done", true)
      callbacks.onError(new Error("temporary"), "transient")
      callbacks.onError(new Error("fatal"), "terminal")
      callbacks.onTextChunk("discard me")
      callbacks.onClearText()
      await callbacks.finish()
      await options.toolContext.signin("graph")
      return {
        usage: {
          input_tokens: 3,
          output_tokens: 1,
          reasoning_tokens: 0,
          total_tokens: 4,
        },
      }
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmThreadPayload)

    expect(mocks.buildSystem).not.toHaveBeenCalled()
    expect(mocks.sendText).not.toHaveBeenCalledWith(expect.objectContaining({
      text: "checking session history...",
    }))
    expect(mocks.sendText).not.toHaveBeenCalledWith(expect.objectContaining({
      text: "\u2717 temporary",
    }))
    expect(mocks.sendText).not.toHaveBeenCalledWith(expect.objectContaining({
      text: "\u2717 fatal",
    }))
    expect(mocks.postTurnTrim).toHaveBeenCalledTimes(1)
  })

  it("appends explicit repair-failure fallback to the agent-visible inbound text", async () => {
    mocks.repairEvent.mockResolvedValueOnce({
      kind: "message",
      eventType: "new-message",
      messageGuid: "repair-failed-msg",
      timestamp: 9,
      fromMe: false,
      sender: {
        provider: "imessage-handle",
        externalId: "owner@example.test",
        rawId: "owner@example.test",
        displayName: "owner@example.test",
      },
      chat: {
        chatGuid: "any;-;owner@example.test",
        chatIdentifier: "owner@example.test",
        isGroup: false,
        sessionKey: "chat:any;-;owner@example.test",
        sendTarget: { kind: "chat_guid", value: "any;-;owner@example.test" },
      },
      text: "",
      textForAgent: "[audio attachment: Audio Message.mp3]",
      attachments: [{ guid: "audio-guid", mimeType: "audio/mp3", transferName: "Audio Message.mp3" }],
      hasPayloadData: false,
      requiresRepair: false,
      repairNotice: "BlueBubbles repair failed: network down",
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmThreadPayload, {
      recordMutation: mocks.recordMutation,
    } as any)

    expect(lastUserMessageContent()).toBe("[audio attachment: Audio Message.mp3]")
    expect(firstRunAgentOptions().orientationFrame.source).toMatchObject({
      repairNotice: "BlueBubbles repair failed: network down",
    })
  })

  it("passes hydrated BlueBubbles media through to the agent as structured user content", async () => {
    mocks.repairEvent.mockResolvedValueOnce({
      kind: "message",
      eventType: "new-message",
      messageGuid: "hydrated-image-msg",
      timestamp: 10,
      fromMe: false,
      sender: {
        provider: "imessage-handle",
        externalId: "owner@example.test",
        rawId: "owner@example.test",
        displayName: "owner@example.test",
      },
      chat: {
        chatGuid: "any;-;owner@example.test",
        chatIdentifier: "owner@example.test",
        isGroup: false,
        sessionKey: "chat:any;-;owner@example.test",
        sendTarget: { kind: "chat_guid", value: "any;-;owner@example.test" },
      },
      text: "",
      textForAgent: "[image attachment: IMG_5045.heic.jpeg (600x800)]",
      attachments: [{ guid: "image-guid", mimeType: "image/jpeg", transferName: "IMG_5045.heic.jpeg", width: 600, height: 800 }],
      hasPayloadData: false,
      requiresRepair: false,
      inputPartsForAgent: [
        {
          type: "image_url",
          image_url: {
            url: "data:image/jpeg;base64,aGVsbG8=",
            detail: "auto",
          },
        },
      ],
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmThreadPayload)

    expect(lastUserMessageContent()).toEqual([
      {
        type: "text",
        text: "[image attachment: IMG_5045.heic.jpeg (600x800)]",
      },
      {
        type: "image_url",
        image_url: {
          url: "data:image/jpeg;base64,aGVsbG8=",
          detail: "auto",
        },
      },
    ])
    expect(firstRunAgentOptions().orientationFrame.source).toMatchObject({
      lane: "top_level",
      defaultReplyTarget: "top_level",
    })
  })

  it("marks handled inbound chats as read when typing starts for a successful turn", async () => {
    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmThreadPayload)

    expect(mocks.markChatRead).toHaveBeenCalledTimes(1)
    expect(mocks.markChatRead).toHaveBeenCalledWith(
      expect.objectContaining({
        chatGuid: "any;-;owner@example.test",
      }),
      expect.any(AbortSignal),
    )
    expect(mocks.markChatRead.mock.invocationCallOrder[0]).toBeLessThan(mocks.sendText.mock.invocationCallOrder[0])
  })

  it("emits a warning instead of failing the turn when mark-read transport throws", async () => {
    const bluebubbles = await import("../../../senses/bluebubbles")
    mocks.markChatRead.mockRejectedValueOnce(new Error("read transport down"))

    await expect(bluebubbles.handleBlueBubblesEvent(dmThreadPayload)).resolves.toEqual(
      expect.objectContaining({
        handled: true,
        notifiedAgent: true,
      }),
    )

    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(
      expect.objectContaining({
        level: "warn",
        event: "senses.bluebubbles_mark_read_error",
        meta: expect.objectContaining({
          chatGuid: "any;-;owner@example.test",
          reason: "read transport down",
        }),
      }),
    )
    expect(mocks.setTyping).toHaveBeenNthCalledWith(1, expect.objectContaining({ chatGuid: "any;-;owner@example.test" }), true, expect.any(AbortSignal))
    expect(mocks.setTyping.mock.invocationCallOrder[0]).toBeLessThan(mocks.sendText.mock.invocationCallOrder[0])
  })

  it("captures string-thrown mark-read failures explicitly too", async () => {
    const bluebubbles = await import("../../../senses/bluebubbles")
    mocks.markChatRead.mockRejectedValueOnce("read transport string failure")

    await bluebubbles.handleBlueBubblesEvent(dmThreadPayload)

    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(
      expect.objectContaining({
        level: "warn",
        event: "senses.bluebubbles_mark_read_error",
        meta: expect.objectContaining({
          reason: "read transport string failure",
        }),
      }),
    )
  })

  it("uses the bound canonical GUID in identifier-only follow-up mark-read warnings", async () => {
    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(identifierBindingPayload)
    mocks.emitNervesEvent.mockClear()
    mocks.markChatRead.mockRejectedValueOnce(new Error("identifier read failure"))

    await bluebubbles.handleBlueBubblesEvent(identifierOnlyPayload)

    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(
      expect.objectContaining({
        level: "warn",
        event: "senses.bluebubbles_mark_read_error",
        meta: expect.objectContaining({
          chatGuid: "any;-;identifier-bound-chat",
          reason: "identifier read failure",
        }),
      }),
    )
  })

  it("emits an explicit nerves error when mutation sidecar recording fails", async () => {
    const bluebubbles = await import("../../../senses/bluebubbles")
    mocks.recordMutation.mockImplementationOnce(() => {
      throw new Error("disk full")
    })

    await bluebubbles.handleBlueBubblesEvent(readPayload, {
      getAgentName: () => "testagent",
      recordMutation: mocks.recordMutation,
    } as any)

    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(
      expect.objectContaining({
        level: "error",
        event: "senses.bluebubbles_mutation_log_error",
        meta: expect.objectContaining({
          messageGuid: "174D57C8-5985-4528-8539-E4DBD777FE59",
          mutationType: "read",
          reason: "disk full",
        }),
      }),
    )
  })

  it("captures string-throw mutation log failures explicitly too", async () => {
    const bluebubbles = await import("../../../senses/bluebubbles")
    mocks.recordMutation.mockImplementationOnce(() => {
      throw "disk offline"
    })

    await bluebubbles.handleBlueBubblesEvent(readPayload, {
      getAgentName: () => "testagent",
      recordMutation: mocks.recordMutation,
    } as any)

    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(
      expect.objectContaining({
        level: "error",
        event: "senses.bluebubbles_mutation_log_error",
        meta: expect.objectContaining({
          reason: "disk offline",
        }),
      }),
    )
  })

  it("does not invent friend identity for an unbound identifier-only repair", async () => {
    const bluebubbles = await import("../../../senses/bluebubbles")
    mocks.repairEvent.mockResolvedValueOnce({
      kind: "message",
      eventType: "new-message",
      messageGuid: "unbound-identifier-repair",
      timestamp: 1,
      fromMe: false,
      sender: {
        provider: "imessage-handle",
        externalId: "sender-a",
        rawId: "sender-a",
        displayName: "Sender A",
      },
      chat: {
        chatIdentifier: "unbound-identifier",
        isGroup: false,
        sessionKey: "chat_identifier:unbound-identifier",
        sendTarget: { kind: "chat_identifier", value: "unbound-identifier" },
      },
      text: "hello",
      textForAgent: "hello",
      attachments: [],
      hasPayloadData: false,
      requiresRepair: false,
    })

    await expect(bluebubbles.handleBlueBubblesEvent({
      ...dmThreadPayload,
      data: {
        ...dmThreadPayload.data,
        guid: "unbound-identifier-input",
      },
    })).rejects.toThrow("semantic_capture_routing_invalid")
    expect(mocks.resolverCtor).not.toHaveBeenCalled()
    expect(mocks.runAgent).not.toHaveBeenCalled()
  })

  it("accepts valid webhook posts and rejects incorrect webhook passwords", async () => {
    const bluebubbles = await import("../../../senses/bluebubbles")
    const handler = bluebubbles.createBlueBubblesWebhookHandler()

    // A wrong password, an empty one and none at all are each refused.
    for (const url of ["/bluebubbles-webhook?password=wrong-token", "/bluebubbles-webhook?password=", "/bluebubbles-webhook"]) {
      const unauthorizedRes = createMockResponse()
      await handler(createMockRequest("POST", url, dmThreadPayload) as any, unauthorizedRes.res as any)
      await unauthorizedRes.done
      expect(unauthorizedRes.res.statusCode).toBe(401)
    }
    expect(mocks.runAgent).not.toHaveBeenCalled()

    const authorizedReq = createMockRequest(
      "POST",
      "/bluebubbles-webhook?password=secret-token",
      dmThreadPayload,
    )
    const authorizedRes = createMockResponse()
    await handler(authorizedReq as any, authorizedRes.res as any)
    await authorizedRes.done

    expect(authorizedRes.res.statusCode).toBe(200)
    expect(authorizedRes.getHeader("content-type")).toContain("application/json")
    expect(authorizedRes.getBody()).toContain("\"queued\":true")
    await waitFor(() => mocks.runAgent.mock.calls.length === 1)
    expect(mocks.runAgent).toHaveBeenCalledTimes(1)
  })

  it("confirms the server runs under the agent's declared host account before taking in a webhook", async () => {
    const { loadAgentConfig } = await import("../../../heart/identity")
    const baseConfig = vi.mocked(loadAgentConfig).getMockImplementation()!
    vi.mocked(loadAgentConfig).mockImplementation(() => ({
      ...baseConfig(),
      senses: { bluebubbles: { enabled: true, hostUsername: "clawdbot" } },
    }) as any)
    hostAccount.verify.mockClear()
    const bluebubbles = await import("../../../senses/bluebubbles")
    const handler = bluebubbles.createBlueBubblesWebhookHandler()
    try {
      const res = createMockResponse()
      await handler(createMockRequest("POST", "/bluebubbles-webhook?password=secret-token", dmThreadPayload) as any, res.res as any)
      await res.done
      expect(res.res.statusCode).toBe(200)
    } finally {
      vi.mocked(loadAgentConfig).mockImplementation(baseConfig)
    }
    expect(hostAccount.verify).toHaveBeenCalledWith({
      agent: "testagent",
      hostUsername: "clawdbot",
      serverUrl: "http://bluebubbles.local",
      password: "secret-token",
      requestTimeoutMs: 30000,
      fresh: true,
      // A webhook can't be asked again, so a server too busy to answer server info doesn't lose it.
      recentConfirmationGraceMs: 600_000,
    })
  })

  it("refuses webhook messages, and starts no work, when the server runs under another account", async () => {
    const verifyHostAccount = vi.fn(async () => {
      throw new Error('the BlueBubbles server runs under macOS account "owner"')
    })
    const bluebubbles = await import("../../../senses/bluebubbles")
    const handler = bluebubbles.createBlueBubblesWebhookHandler({ verifyHostAccount })
    const stringRes = createMockResponse()
    await bluebubbles.createBlueBubblesWebhookHandler({ verifyHostAccount: async () => { throw "not confirmed" } })(
      createMockRequest("POST", "/bluebubbles-webhook?password=secret-token", dmThreadPayload) as any,
      stringRes.res as any,
    )
    await stringRes.done
    expect(stringRes.res.statusCode).toBe(403)
    expect(JSON.parse(stringRes.getBody()).error).toBe("not confirmed")

    const unauthorizedRes = createMockResponse()
    await handler(createMockRequest("POST", "/bluebubbles-webhook?password=wrong-token", dmThreadPayload) as any, unauthorizedRes.res as any)
    await unauthorizedRes.done
    expect(unauthorizedRes.res.statusCode).toBe(401)
    expect(verifyHostAccount).not.toHaveBeenCalled()

    const res = createMockResponse()
    await handler(createMockRequest("POST", "/bluebubbles-webhook?password=secret-token", dmThreadPayload) as any, res.res as any)
    await res.done

    expect(res.res.statusCode).toBe(403)
    expect(JSON.parse(res.getBody())).toEqual({
      handled: false,
      notifiedAgent: false,
      error: 'the BlueBubbles server runs under macOS account "owner"',
    })
    await flushAsyncWork()
    expect(mocks.runAgent).not.toHaveBeenCalled()
  })

  it("durably captures valid webhook messages and responds before slow turn handling completes", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    const deferred = createDeferred()
    mocks.runAgent.mockImplementationOnce(() => deferred.promise)

    const bluebubbles = await import("../../../senses/bluebubbles")
    const handler = bluebubbles.createBlueBubblesWebhookHandler()

    const req = createMockRequest(
      "POST",
      "/bluebubbles-webhook?password=secret-token",
      dmThreadPayload,
    )
    const res = createMockResponse()
    await handler(req as any, res.res as any)
    await res.done

    expect(res.res.statusCode).toBe(200)
    expect(res.getBody()).toContain("\"queued\":true")
    const { listRecordedBlueBubblesInbound } = await import("../../../senses/bluebubbles/inbound-log")
    expect(listRecordedBlueBubblesInbound("testagent")).toEqual([
      expect.objectContaining({
        messageGuid: expect.any(String),
        source: "webhook",
      }),
    ])
    expect(mocks.runAgent).toHaveBeenCalledTimes(0)

    await waitFor(() => mocks.runAgent.mock.calls.length === 1)
    deferred.resolve(undefined)
    await flushAsyncWork()
  })

  it("acks from-me webhook messages without capturing inbound sidecars", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)

    const bluebubbles = await import("../../../senses/bluebubbles")
    const handler = bluebubbles.createBlueBubblesWebhookHandler()

    const req = createMockRequest("POST", "/bluebubbles-webhook?password=secret-token", fromMePayload)
    const res = createMockResponse()
    await handler(req as any, res.res as any)
    await res.done

    expect(res.res.statusCode).toBe(200)
    expect(res.getBody()).toContain("\"kind\":\"message\"")
    expect(res.getBody()).toContain("\"queued\":true")
    const { listRecordedBlueBubblesInbound } = await import("../../../senses/bluebubbles/inbound-log")
    expect(listRecordedBlueBubblesInbound("testagent")).toEqual([])
    await waitFor(() => mocks.emitNervesEvent.mock.calls.some(
      (call: unknown[]) => (call[0] as { event?: string })?.event === "senses.bluebubbles_from_me_ignored",
    ))
    expect(mocks.runAgent).not.toHaveBeenCalled()
  })

  it("acks a webhook with missing direction as audit-only without queuing a turn", async () => {
    const tempAgentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(tempAgentRoot)
    const { isFromMe: _omitted, ...data } = dmThreadPayload.data
    const payload = {
      ...dmThreadPayload,
      data: { ...data, guid: "WEBHOOK-UNKNOWN-DIRECTION" },
    }

    const bluebubbles = await import("../../../senses/bluebubbles")
    const handler = bluebubbles.createBlueBubblesWebhookHandler()
    const req = createMockRequest("POST", "/bluebubbles-webhook?password=secret-token", payload)
    const res = createMockResponse()
    await handler(req as any, res.res as any)
    await res.done

    expect(res.res.statusCode).toBe(200)
    expect(JSON.parse(res.getBody())).toEqual(expect.objectContaining({
      handled: true,
      notifiedAgent: false,
      kind: "message",
      queued: false,
      reason: "ignored",
    }))
    expect(mocks.writeSemanticCapture).not.toHaveBeenCalled()
    expect(mocks.runAgent).not.toHaveBeenCalled()
  })

  it("durably records webhook mutations before acknowledging", async () => {
    const bluebubbles = await import("../../../senses/bluebubbles")
    const handler = bluebubbles.createBlueBubblesWebhookHandler({
      getAgentName: () => "testagent",
      recordMutation: mocks.recordMutation,
    } as any)

    const req = createMockRequest("POST", "/bluebubbles-webhook?password=secret-token", readPayload)
    const res = createMockResponse()
    await handler(req as any, res.res as any)
    await res.done

    expect(res.res.statusCode).toBe(200)
    expect(res.getBody()).toContain("\"kind\":\"mutation\"")
    expect(res.getBody()).toContain("\"queued\":true")
    expect(mocks.recordMutation).toHaveBeenCalledWith(
      "testagent",
      expect.objectContaining({
        kind: "mutation",
        mutationType: "read",
        messageGuid: "174D57C8-5985-4528-8539-E4DBD777FE59",
      }),
    )
    await flushAsyncWork()
  })

  it("keeps webhook mutation ACKs durable when sidecar recording fails", async () => {
    const bluebubbles = await import("../../../senses/bluebubbles")
    mocks.recordMutation.mockImplementationOnce(() => {
      throw new Error("webhook mutation disk full")
    })
    const handler = bluebubbles.createBlueBubblesWebhookHandler({
      getAgentName: () => "testagent",
      recordMutation: mocks.recordMutation,
    } as any)

    const req = createMockRequest("POST", "/bluebubbles-webhook?password=secret-token", readPayload)
    const res = createMockResponse()
    await handler(req as any, res.res as any)
    await res.done

    expect(res.res.statusCode).toBe(200)
    expect(res.getBody()).toContain("\"queued\":true")
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(
      expect.objectContaining({
        level: "error",
        event: "senses.bluebubbles_mutation_log_error",
        meta: expect.objectContaining({
          messageGuid: "174D57C8-5985-4528-8539-E4DBD777FE59",
          mutationType: "read",
          reason: "webhook mutation disk full",
        }),
      }),
    )
    await flushAsyncWork()
  })

  it("records string-thrown webhook mutation sidecar failures", async () => {
    const bluebubbles = await import("../../../senses/bluebubbles")
    mocks.recordMutation.mockImplementationOnce(() => {
      throw "webhook mutation disk offline"
    })
    const handler = bluebubbles.createBlueBubblesWebhookHandler({
      getAgentName: () => "testagent",
      recordMutation: mocks.recordMutation,
    } as any)

    const req = createMockRequest("POST", "/bluebubbles-webhook?password=secret-token", readPayload)
    const res = createMockResponse()
    await handler(req as any, res.res as any)
    await res.done

    expect(res.res.statusCode).toBe(200)
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(
      expect.objectContaining({
        level: "error",
        event: "senses.bluebubbles_mutation_log_error",
        meta: expect.objectContaining({
          reason: "webhook mutation disk offline",
        }),
      }),
    )
    await flushAsyncWork()
  })

  it("logs asynchronous webhook processing failures after durable ACK", async () => {
    const bluebubbles = await import("../../../senses/bluebubbles")
    mocks.repairEvent.mockRejectedValueOnce(new Error("async repair blew up"))
    const handler = bluebubbles.createBlueBubblesWebhookHandler()

    const req = createMockRequest("POST", "/bluebubbles-webhook?password=secret-token", dmThreadPayload)
    const res = createMockResponse()
    await handler(req as any, res.res as any)
    await res.done

    expect(res.res.statusCode).toBe(200)
    await waitFor(() => mocks.emitNervesEvent.mock.calls.some(
      (call: unknown[]) => (call[0] as { event?: string; meta?: { reason?: string } })?.event === "senses.bluebubbles_webhook_async_error"
        && (call[0] as { meta?: { reason?: string } }).meta?.reason === "async repair blew up",
    ))
  })

  it("logs string-thrown asynchronous webhook processing failures after durable ACK", async () => {
    const bluebubbles = await import("../../../senses/bluebubbles")
    mocks.repairEvent.mockRejectedValueOnce("async repair string blew up")
    const handler = bluebubbles.createBlueBubblesWebhookHandler()

    const req = createMockRequest("POST", "/bluebubbles-webhook?password=secret-token", dmThreadPayload)
    const res = createMockResponse()
    await handler(req as any, res.res as any)
    await res.done

    expect(res.res.statusCode).toBe(200)
    await waitFor(() => mocks.emitNervesEvent.mock.calls.some(
      (call: unknown[]) => (call[0] as { event?: string; meta?: { reason?: string } })?.event === "senses.bluebubbles_webhook_async_error"
        && (call[0] as { meta?: { reason?: string } }).meta?.reason === "async repair string blew up",
    ))
  })

  it("returns explicit webhook errors for missing routes, methods, bad json, and runtime failures", async () => {
    const bluebubbles = await import("../../../senses/bluebubbles")
    const handler = bluebubbles.createBlueBubblesWebhookHandler()

    const notFoundReq = createMockRequest("POST", "/wrong-path", dmThreadPayload)
    const notFoundRes = createMockResponse()
    await handler(notFoundReq as any, notFoundRes.res as any)
    await notFoundRes.done
    expect(notFoundRes.res.statusCode).toBe(404)

    const methodReq = createMockRequest("GET", "/bluebubbles-webhook?password=secret-token")
    const methodRes = createMockResponse()
    await handler(methodReq as any, methodRes.res as any)
    await methodRes.done
    expect(methodRes.res.statusCode).toBe(405)

    const defaultUrlReq = createMockRequest("POST", "/ignored", dmThreadPayload)
    ;(defaultUrlReq as any).url = undefined
    const defaultUrlRes = createMockResponse()
    await handler(defaultUrlReq as any, defaultUrlRes.res as any)
    await defaultUrlRes.done
    expect(defaultUrlRes.res.statusCode).toBe(404)

    const badJsonReq = createMockRequest("POST", "/bluebubbles-webhook?password=secret-token", "not json")
    const badJsonRes = createMockResponse()
    await handler(badJsonReq as any, badJsonRes.res as any)
    await badJsonRes.done
    expect(badJsonRes.res.statusCode).toBe(400)

    const brokenStreamReq = {
      method: "POST",
      url: "/bluebubbles-webhook?password=secret-token",
      async *[Symbol.asyncIterator]() {
        throw "stream broke"
      },
    }
    const brokenStreamRes = createMockResponse()
    await handler(brokenStreamReq as any, brokenStreamRes.res as any)
    await brokenStreamRes.done
    expect(brokenStreamRes.res.statusCode).toBe(400)

    const malformedPayloadReq = createMockRequest(
      "POST",
      "/bluebubbles-webhook?password=secret-token",
      {
        type: "new-message",
        data: {
          text: "missing guid",
        },
      },
    )
    const malformedPayloadRes = createMockResponse()
    await handler(malformedPayloadReq as any, malformedPayloadRes.res as any)
    await malformedPayloadRes.done
    expect(malformedPayloadRes.res.statusCode).toBe(500)
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(
      expect.objectContaining({
        level: "error",
        event: "senses.bluebubbles_webhook_error",
        meta: expect.objectContaining({
          reason: "BlueBubbles payload is missing data.guid",
        }),
      }),
    )

    mocks.repairEvent.mockRejectedValueOnce(new Error("repair blew up"))
    const boomReq = createMockRequest("POST", "/bluebubbles-webhook?password=secret-token", dmThreadPayload)
    const boomRes = createMockResponse()
    await handler(boomReq as any, boomRes.res as any)
    await boomRes.done
    expect(boomRes.res.statusCode).toBe(200)
    expect(boomRes.getBody()).toContain("\"queued\":true")
    await waitFor(() => mocks.emitNervesEvent.mock.calls.some(
      (call: unknown[]) => (call[0] as { event?: string; meta?: { reason?: string } })?.event === "senses.bluebubbles_webhook_async_error"
        && (call[0] as { meta?: { reason?: string } }).meta?.reason === "repair blew up",
    ))

    mocks.repairEvent.mockRejectedValueOnce("repair string blew up")
    const stringBoomReq = createMockRequest("POST", "/bluebubbles-webhook?password=secret-token", dmThreadPayload)
    const stringBoomRes = createMockResponse()
    await handler(stringBoomReq as any, stringBoomRes.res as any)
    await stringBoomRes.done
    expect(stringBoomRes.res.statusCode).toBe(200)
    expect(stringBoomRes.getBody()).toContain("\"queued\":true")
    await waitFor(() => mocks.emitNervesEvent.mock.calls.some(
      (call: unknown[]) => (call[0] as { event?: string; meta?: { reason?: string } })?.event === "senses.bluebubbles_webhook_async_error"
        && (call[0] as { meta?: { reason?: string } }).meta?.reason === "repair string blew up",
    ))
  })

  it("publishes the semantic capture before acknowledging a valid webhook", async () => {
    const order: string[] = []
    mocks.writeSemanticCapture.mockImplementationOnce(() => {
      order.push("capture")
      return "semantic_capture_published"
    })
    const bluebubbles = await import("../../../senses/bluebubbles")
    const handler = bluebubbles.createBlueBubblesWebhookHandler()
    const payload = {
      ...dmTopLevelPayload,
      data: {
        ...dmTopLevelPayload.data,
        handle: { address: "casey@example.test", service: "iMessage" },
      },
    }
    const req = createMockRequest(
      "POST",
      "/bluebubbles-webhook?password=secret-token",
      payload,
    )
    const res = createMockResponse(() => order.push("ack"))

    await handler(req as any, res.res as any)
    await res.done
    await new Promise((resolve) => setTimeout(resolve, 0))
    await flushAsyncWork()

    expect(order.slice(0, 2)).toEqual(["capture", "ack"])
    expect(res.res.statusCode).toBe(200)
    expect(mocks.writeSemanticCapture).toHaveBeenCalledWith(
      "testagent",
      expect.objectContaining({
        schemaVersion: 1,
        event: expect.objectContaining({
          kind: "message",
          eventGuid: "B20D4E2B-2E6E-48B5-95CD-6E24A368E4A7",
          actor: expect.objectContaining({ externalId: "casey@example.test" }),
        }),
      }),
    )
    expect(mocks.runAgent).toHaveBeenCalledTimes(1)
  })

  it("returns the exact retryable response and starts no work when semantic capture fails", async () => {
    mocks.writeSemanticCapture.mockImplementationOnce(() => {
      throw new Error("semantic_capture_failed")
    })
    const bluebubbles = await import("../../../senses/bluebubbles")
    const handler = bluebubbles.createBlueBubblesWebhookHandler()
    const req = createMockRequest(
      "POST",
      "/bluebubbles-webhook?password=secret-token",
      dmTopLevelPayload,
    )
    const res = createMockResponse()

    await handler(req as any, res.res as any)
    await res.done
    await new Promise((resolve) => setTimeout(resolve, 0))
    await flushAsyncWork()

    expect(res.res.statusCode).toBe(503)
    expect(res.getHeader("content-type")).toBe("application/json")
    expect(res.getBody()).toBe('{"ok":false,"error":"semantic_capture_failed"}')
    expect(mocks.acquireSemanticClaim).not.toHaveBeenCalled()
    expect(mocks.repairEvent).not.toHaveBeenCalled()
    expect(mocks.handleInboundTurn).not.toHaveBeenCalled()
    expect(mocks.writeSemanticHandled).not.toHaveBeenCalled()
  })

  it("returns the exact retryable response for a mutation identity collision", async () => {
    mocks.writeSemanticCapture.mockReturnValueOnce("semantic_identity_collision")
    const bluebubbles = await import("../../../senses/bluebubbles")
    const handler = bluebubbles.createBlueBubblesWebhookHandler()
    const req = createMockRequest(
      "POST",
      "/bluebubbles-webhook?password=secret-token",
      reactionPayload,
    )
    const res = createMockResponse()

    await handler(req as any, res.res as any)
    await res.done
    await new Promise((resolve) => setTimeout(resolve, 0))
    await flushAsyncWork()

    expect(res.res.statusCode).toBe(503)
    expect(res.getHeader("content-type")).toBe("application/json")
    expect(res.getBody()).toBe('{"ok":false,"error":"semantic_capture_failed"}')
    expect(mocks.acquireSemanticClaim).not.toHaveBeenCalled()
    expect(mocks.repairEvent).not.toHaveBeenCalled()
    expect(mocks.recordMutation).not.toHaveBeenCalled()
    expect(mocks.handleInboundTurn).not.toHaveBeenCalled()
    expect(mocks.writeSemanticHandled).not.toHaveBeenCalled()
  })

  it("claims a durable semantic capture before repair and writes handled before release", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    const order: string[] = []
    let publishedCapture: { canonicalKey: string; keyHash: string } | null = null
    mocks.writeSemanticCapture.mockImplementationOnce((_agentName: string, capture: any) => {
      order.push("capture")
      publishedCapture = capture
      return "semantic_capture_published"
    })
    const defaultAcquire = mocks.acquireSemanticClaim.getMockImplementation()!
    let acquiredLease: unknown
    mocks.acquireSemanticClaim.mockImplementationOnce(async (...args: any[]) => {
      order.push("claim")
      acquiredLease = await defaultAcquire(...args)
      return acquiredLease
    })
    mocks.repairEvent.mockImplementationOnce(async (event: unknown) => {
      order.push("repair")
      return event
    })
    const defaultHandle = mocks.handleInboundTurn.getMockImplementation()!
    mocks.handleInboundTurn.mockImplementationOnce(async (...args: any[]) => {
      order.push("handle")
      return defaultHandle(...args)
    })
    mocks.writeSemanticHandled.mockImplementationOnce(() => {
      order.push("handled")
      return "semantic_handled_published"
    })
    mocks.releaseSemanticClaim.mockImplementationOnce(() => {
      order.push("release")
      return true
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)

    expect(order).toEqual(["capture", "claim", "repair", "handle", "handled", "release"])
    expect(publishedCapture).not.toBeNull()
    expect(mocks.acquireSemanticClaim).toHaveBeenCalledWith("testagent", {
      canonicalKey: publishedCapture!.canonicalKey,
      keyHash: publishedCapture!.keyHash,
    })
    expect(mocks.writeSemanticHandled).toHaveBeenCalledWith(
      "testagent",
      expect.objectContaining({
        schemaVersion: 1,
        canonicalKey: publishedCapture!.canonicalKey,
        keyHash: publishedCapture!.keyHash,
        outcome: "message_completed",
        detailCode: null,
      }),
    )
    expect(mocks.releaseSemanticClaim).toHaveBeenCalledWith("testagent", acquiredLease)
  })

  it("leaves a timed-out semantic claim pending without repair or handling", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    let publishedCapture: { canonicalKey: string; keyHash: string } | null = null
    mocks.writeSemanticCapture.mockImplementationOnce((_agentName: string, capture: any) => {
      publishedCapture = capture
      return "semantic_capture_published"
    })
    mocks.acquireSemanticClaim.mockResolvedValueOnce({
      status: "timeout",
      code: "semantic_claim_timeout",
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)

    expect(result).toEqual({
      handled: false,
      notifiedAgent: false,
      kind: "message",
      reason: "semantic_claim_timeout",
    })
    expect(publishedCapture).not.toBeNull()
    expect(mocks.acquireSemanticClaim).toHaveBeenCalledWith("testagent", {
      canonicalKey: publishedCapture!.canonicalKey,
      keyHash: publishedCapture!.keyHash,
    })
    expect(mocks.writeSemanticCapture).toHaveBeenCalledTimes(1)
    expect(mocks.repairEvent).not.toHaveBeenCalled()
    expect(mocks.handleInboundTurn).not.toHaveBeenCalled()
    expect(mocks.writeSemanticHandled).not.toHaveBeenCalled()
    expect(mocks.releaseSemanticClaim).not.toHaveBeenCalled()
  })

  it("clears the observation fence when direct semantic capture throws", async () => {
    mocks.writeSemanticCapture.mockImplementationOnce(() => {
      throw new Error("direct capture unavailable")
    })
    const bluebubbles = await import("../../../senses/bluebubbles")

    await expect(bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload))
      .rejects.toThrow("direct capture unavailable")

    const followup = {
      ...dmTopLevelPayload,
      data: {
        ...dmTopLevelPayload.data,
        guid: "DIRECT-CAPTURE-RECOVERED",
        text: "the next same-chat turn still runs",
      },
    }
    await expect(bluebubbles.handleBlueBubblesEvent(followup)).resolves.toEqual(
      expect.objectContaining({ handled: true, notifiedAgent: true }),
    )
    expect(mocks.handleInboundTurn).toHaveBeenCalledTimes(1)
  })

  it("clears the observation fence when semantic claim acquisition rejects", async () => {
    mocks.acquireSemanticClaim.mockRejectedValueOnce(new Error("claim storage unavailable"))
    const bluebubbles = await import("../../../senses/bluebubbles")

    await expect(bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload))
      .rejects.toThrow("claim storage unavailable")

    const followup = {
      ...dmTopLevelPayload,
      data: {
        ...dmTopLevelPayload.data,
        guid: "CLAIM-RECOVERED",
        text: "the next same-chat claim still runs",
      },
    }
    await expect(bluebubbles.handleBlueBubblesEvent(followup)).resolves.toEqual(
      expect.objectContaining({ handled: true, notifiedAgent: true }),
    )
    expect(mocks.handleInboundTurn).toHaveBeenCalledTimes(1)
  })

  it("recovers after restart when the webhook process stops after capture and before claim", async () => {
    vi.useFakeTimers()
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    const capture = await makeStoredSemanticCapture()
    const bluebubbles = await import("../../../senses/bluebubbles")
    const handler = bluebubbles.createBlueBubblesWebhookHandler()
    const req = createMockRequest(
      "POST",
      "/bluebubbles-webhook?password=secret-token",
      dmTopLevelPayload,
    )
    const res = createMockResponse()

    await handler(req as any, res.res as any)
    await res.done

    expect(res.res.statusCode).toBe(200)
    expect(mocks.writeSemanticCapture).toHaveBeenCalledTimes(1)
    expect(mocks.acquireSemanticClaim).not.toHaveBeenCalled()
    expect(mocks.repairEvent).not.toHaveBeenCalled()
    vi.clearAllTimers()
    vi.useRealTimers()

    mocks.listPendingSemanticCaptures.mockReturnValue([capture])
    vi.resetModules()
    const restarted = await import("../../../senses/bluebubbles")
    const result = await restarted.recoverCapturedBlueBubblesInboundMessages()

    expect(result).toEqual({ recovered: 1, skipped: 0, failed: 0 })
    expect(mocks.acquireSemanticClaim).toHaveBeenCalledTimes(1)
    expect(mocks.repairEvent).toHaveBeenCalledTimes(1)
    expect(mocks.runAgent).toHaveBeenCalledTimes(1)
    expect(mocks.writeSemanticHandled).toHaveBeenCalledTimes(1)
  })

  it("replays a recovered inbound whose text reached the session but never got a reply before the process died", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    const capture = await queueStoredSemanticCapture()
    // The turn saves the friend's message before the model runs. A process that
    // died mid-turn leaves it as the unanswered tail of the session.
    mocks.loadSession.mockReturnValue({
      messages: [
        { role: "system", content: "system prompt" },
        { role: "user", content: "earlier question" },
        { role: "assistant", content: "earlier answer" },
        { role: "user", content: dmTopLevelPayload.data.text },
      ],
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.recoverCapturedBlueBubblesInboundMessages()

    expect(result).toEqual({ recovered: 1, skipped: 0, failed: 0 })
    expect(mocks.emitNervesEvent).not.toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_recovery_skip",
    }))
    expect(mocks.runAgent).toHaveBeenCalledTimes(1)
    const friendTurns = firstRunAgentMessages().filter((message: any) => (
      message.role === "user" && JSON.stringify(message.content).includes(dmTopLevelPayload.data.text)
    ))
    expect(friendTurns).toHaveLength(1)
    expect(mocks.sendText).toHaveBeenCalledTimes(1)
    expect(mocks.writeSemanticHandled).toHaveBeenCalledWith(
      "testagent",
      expect.objectContaining({ keyHash: capture.keyHash, outcome: "message_completed" }),
    )
  })

  it("replays a recovered inbound when the only later assistant message is a proactive send recorded in the session", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    const capture = await queueStoredSemanticCapture()
    const { recordedOutboundText } = await import("../../../mind/outbound-record")
    mocks.loadSession.mockReturnValue({
      messages: [
        { role: "system", content: "system prompt" },
        { role: "user", content: dmTopLevelPayload.data.text },
        { role: "assistant", content: recordedOutboundText({ originLabel: "a proactive message", content: "unrelated heads-up" }) },
      ],
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.recoverCapturedBlueBubblesInboundMessages()

    expect(result).toEqual({ recovered: 1, skipped: 0, failed: 0 })
    expect(mocks.runAgent).toHaveBeenCalledTimes(1)
    expect(mocks.writeSemanticHandled).toHaveBeenCalledWith(
      "testagent",
      expect.objectContaining({ keyHash: capture.keyHash, outcome: "message_completed" }),
    )
  })

  it("skips a recovered inbound that a later reply in the session already answered", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    const capture = await queueStoredSemanticCapture()
    mocks.loadSession.mockReturnValue({
      messages: [
        { role: "system", content: "system prompt" },
        { role: "user", content: dmTopLevelPayload.data.text },
        { role: "assistant", content: "answered before the restart" },
      ],
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.recoverCapturedBlueBubblesInboundMessages()

    expect(result).toEqual({ recovered: 0, skipped: 1, failed: 0 })
    expect(mocks.runAgent).not.toHaveBeenCalled()
    expect(mocks.writeSemanticHandled).toHaveBeenCalledWith(
      "testagent",
      expect.objectContaining({ keyHash: capture.keyHash, outcome: "message_observed" }),
    )
  })

  it("rebuilds a recovered turn from the durable capture when BlueBubbles no longer has the message", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    await queueStoredSemanticCapture()
    mocks.repairEvent.mockImplementationOnce(async (event: any) => ({
      ...event,
      requiresRepair: false,
      repairNotice: "BlueBubbles repair failed: Message does not exist!",
    }))

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.recoverCapturedBlueBubblesInboundMessages()

    expect(result).toEqual({ recovered: 1, skipped: 0, failed: 0 })
    expect(mocks.runAgent).toHaveBeenCalledTimes(1)
    expect(JSON.stringify(lastUserMessageContent())).toContain(dmTopLevelPayload.data.text)
    expect(mocks.sendText).toHaveBeenCalledTimes(1)
  })

  it("reaps an unreleased claim after process death and recovers exactly once across fresh runtimes", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    const capture = await makeStoredSemanticCapture()
    mocks.listPendingSemanticCaptures.mockReturnValue([capture])
    const defaultAcquire = mocks.acquireSemanticClaim.getMockImplementation()!
    let handledRecord: any = null
    mocks.acquireSemanticClaim.mockImplementation(async (...args: any[]) => (
      handledRecord
        ? { status: "already_handled", record: handledRecord }
        : defaultAcquire(...args)
    ))
    mocks.writeSemanticHandled.mockImplementation((_agentName: string, record: any) => {
      handledRecord = record
      return "semantic_handled_published"
    })
    mocks.repairEvent.mockRejectedValueOnce(new Error("worker crashed after claim"))
    mocks.releaseSemanticClaim.mockImplementationOnce(() => {
      throw new Error("process terminated before claim release")
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    await expect(bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload))
      .rejects.toThrow("process terminated before claim release")
    expect(mocks.releaseSemanticClaim).toHaveBeenCalledTimes(1)
    expect(mocks.writeSemanticHandled).not.toHaveBeenCalled()

    // The real store reaps this lease from PID/boot/process-start evidence.
    // Clearing only the mock's process-local view models the fresh runtime.
    mocks.semanticClaims.clear()
    vi.resetModules()
    const restarted = await import("../../../senses/bluebubbles")
    const recovered = await restarted.recoverCapturedBlueBubblesInboundMessages()

    vi.resetModules()
    const restartedAgain = await import("../../../senses/bluebubbles")
    const duplicate = await restartedAgain.recoverCapturedBlueBubblesInboundMessages()

    expect(recovered).toEqual({ recovered: 1, skipped: 0, failed: 0 })
    expect(duplicate).toEqual({ recovered: 0, skipped: 1, failed: 0 })
    expect(mocks.acquireSemanticClaim).toHaveBeenCalledTimes(3)
    expect(mocks.repairEvent).toHaveBeenCalledTimes(2)
    expect(mocks.runAgent).toHaveBeenCalledTimes(1)
    expect(mocks.writeSemanticHandled).toHaveBeenCalledTimes(1)
    expect(mocks.releaseSemanticClaim).toHaveBeenCalledTimes(2)
  })

  it("collapses repeated new/new/updated reaction aliases onto one handled semantic turn", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    const handledKeys = new Set<string>()
    const leases = new Map<string, unknown>()
    mocks.acquireSemanticClaim.mockImplementation(async (
      _agentName: string,
      identity: { canonicalKey: string; keyHash: string },
    ) => {
      if (handledKeys.has(identity.keyHash)) {
        return {
          status: "already_handled",
          record: expect.objectContaining({ keyHash: identity.keyHash }),
        }
      }
      const lease = {
        status: "acquired",
        record: {
          schemaVersion: 1,
          canonicalKey: identity.canonicalKey,
          keyHash: identity.keyHash,
          owner: {
            operationId: `semantic-handle:${identity.keyHash}`,
            pid: 4242,
            bootIdentity: "test-boot",
            processStartedAt: "test-process",
            acquiredAt: "2026-07-30T18:00:00.000Z",
          },
        },
      }
      leases.set(identity.keyHash, lease)
      return lease
    })
    mocks.writeSemanticHandled.mockImplementation((
      _agentName: string,
      record: { keyHash: string },
    ) => {
      handledKeys.add(record.keyHash)
      return "semantic_handled_published"
    })
    const updatedAlias = { ...reactionPayload, type: "updated-message" }

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(reactionPayload)
    await bluebubbles.handleBlueBubblesEvent(reactionPayload)
    await bluebubbles.handleBlueBubblesEvent(updatedAlias)

    const captures = mocks.writeSemanticCapture.mock.calls.map((call: unknown[]) => call[1] as {
      canonicalKey: string
      keyHash: string
    })
    expect(new Set(captures.map((capture) => capture.keyHash)).size).toBe(1)
    expect(mocks.writeSemanticCapture).toHaveBeenCalledTimes(3)
    expect(mocks.acquireSemanticClaim).toHaveBeenCalledTimes(3)
    const capturedIdentity = {
      canonicalKey: captures[0]!.canonicalKey,
      keyHash: captures[0]!.keyHash,
    }
    expect(mocks.acquireSemanticClaim.mock.calls.map((call: unknown[]) => call[1])).toEqual([
      capturedIdentity,
      capturedIdentity,
      capturedIdentity,
    ])
    expect(leases.size).toBe(1)
    expect(mocks.repairEvent).not.toHaveBeenCalled()
    expect(mocks.runAgent).toHaveBeenCalledTimes(1)
    expect(mocks.writeSemanticHandled).toHaveBeenCalledTimes(1)
    expect(mocks.writeSemanticHandled).toHaveBeenCalledWith(
      "testagent",
      expect.objectContaining({
        ...capturedIdentity,
        outcome: "message_completed",
      }),
    )
  })

  it("keeps pre-v1 inbound and group mutation rows audit-only without synthesizing an actor", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    const { normalizeBlueBubblesEvent } = await import("../../../senses/bluebubbles/model")
    const { recordBlueBubblesInbound } = await import("../../../senses/bluebubbles/inbound-log")
    const { recordBlueBubblesMutation } = await import("../../../senses/bluebubbles/mutation-log")
    recordBlueBubblesInbound(
      "testagent",
      normalizeBlueBubblesEvent(groupThreadPayload) as any,
      "webhook",
    )
    recordBlueBubblesMutation("testagent", normalizeBlueBubblesEvent({
      ...readPayload,
      data: {
        ...readPayload.data,
        chats: groupThreadPayload.data.chats,
      },
    }) as any)

    const bluebubbles = await import("../../../senses/bluebubbles")
    const captured = await bluebubbles.recoverCapturedBlueBubblesInboundMessages()
    const mutations = await bluebubbles.recoverMissedBlueBubblesMessages()

    expect(captured.recovered).toBe(0)
    expect(mutations.recovered).toBe(0)
    expect(mocks.repairEvent).not.toHaveBeenCalled()
    expect(mocks.handleInboundTurn).not.toHaveBeenCalled()
    expect(mocks.runAgent).not.toHaveBeenCalled()
    expect(mocks.sendText).not.toHaveBeenCalled()
    expect(mocks.acquireSemanticClaim).not.toHaveBeenCalled()
    expect(mocks.writeSemanticHandled).not.toHaveBeenCalled()
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_legacy_recovery_blocked",
      meta: expect.objectContaining({
        schemaVersion: 0,
        actorPresent: false,
        reason: "legacy_or_actorless",
      }),
    }))
  })

  it("treats known guidless BlueBubbles chat state events as ignorable webhook noise", async () => {
    const bluebubbles = await import("../../../senses/bluebubbles")
    const handler = bluebubbles.createBlueBubblesWebhookHandler()

    const req = createMockRequest(
      "POST",
      "/bluebubbles-webhook?password=secret-token",
      {
        type: "chat-read-status-changed",
        data: {
          chatGuid: "any;-;casey@example.test",
        },
      },
    )
    const res = createMockResponse()
    await handler(req as any, res.res as any)
    await res.done

    expect(res.res.statusCode).toBe(200)
    expect(res.getBody()).toContain("\"reason\":\"ignored\"")
    expect(mocks.repairEvent).not.toHaveBeenCalled()
    const webhookErrors = mocks.emitNervesEvent.mock.calls.filter(
      (call: unknown[]) => (call[0] as { event?: string })?.event === "senses.bluebubbles_webhook_error",
    )
    expect(webhookErrors).toHaveLength(0)
  })

  it("returns an explicit ignored result for guidless BlueBubbles state events", async () => {
    const bluebubbles = await import("../../../senses/bluebubbles")

    const result = await bluebubbles.handleBlueBubblesEvent({
      type: "chat-read-status-changed",
      data: {
        chatGuid: "any;-;peer@example.test",
      },
    })

    expect(result).toEqual({
      handled: true,
      notifiedAgent: false,
      reason: "ignored",
    })
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(
      expect.objectContaining({
        event: "senses.bluebubbles_event_skipped",
        meta: expect.objectContaining({
          eventType: "chat-read-status-changed",
        }),
      }),
    )
  })

  it("rethrows unexpected normalization failures from handleBlueBubblesEvent", async () => {
    const bluebubbles = await import("../../../senses/bluebubbles")

    await expect(
      bluebubbles.handleBlueBubblesEvent({
        type: "new-message",
        data: {
          text: "missing guid",
        },
      }),
    ).rejects.toThrow("BlueBubbles payload is missing data.guid")
  })

  it("starts an HTTP server on the configured BlueBubbles port", async () => {
    const closableServer = createClosableServer()
    mocks.createServer.mockReturnValue(closableServer.server as any)
    const { loadAgentConfig } = await import("../../../heart/identity")
    const baseConfig = vi.mocked(loadAgentConfig).getMockImplementation()!
    vi.mocked(loadAgentConfig).mockImplementation(() => ({
      ...baseConfig(),
      senses: { bluebubbles: { enabled: true, hostUsername: "clawdbot" } },
    }) as any)
    const bluebubbles = await import("../../../senses/bluebubbles")
    try {
      bluebubbles.startBlueBubblesApp()
    } finally {
      vi.mocked(loadAgentConfig).mockImplementation(baseConfig)
    }

    expect(mocks.createServer).toHaveBeenCalledTimes(1)
    // Only this Mac reaches the webhook: the reconciler registers it at http://127.0.0.1.
    expect(closableServer.server.listen).toHaveBeenCalledWith(18790, "127.0.0.1", expect.any(Function))
    expect(mocks.createWebhookReconciler).toHaveBeenCalledWith({
      serverUrl: "http://bluebubbles.local",
      password: "secret-token",
      callbackPort: 18790,
      callbackPath: "/bluebubbles-webhook",
      agentName: "testagent",
      machineId: "machine_test",
      requestTimeoutMs: 30000,
      listenerReady: true,
      hostUsername: "clawdbot",
    })
    await flushAsyncWork()
    closableServer.close()
    expect(mocks.webhookReconcilerClose).toHaveBeenCalledOnce()
  })

  it("repairs and handles a captured v1 message once during recovery", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    const capture = await makeStoredSemanticCapture({
      ...dmTopLevelPayload,
      data: {
        ...dmTopLevelPayload.data,
        guid: "missed-message-guid",
        text: "you there?",
      },
    })
    mocks.listPendingSemanticCaptures.mockReturnValue([capture])
    mocks.repairEvent.mockResolvedValueOnce({
      kind: "message",
      eventType: "new-message",
      messageGuid: "missed-message-guid",
      timestamp: Date.parse("2026-03-11T18:14:00.000Z"),
      fromMe: false,
      sender: {
        provider: "imessage-handle",
        externalId: "owner@example.test",
        rawId: "owner@example.test",
        displayName: "owner@example.test",
      },
      chat: {
        chatGuid: "any;-;owner@example.test",
        chatIdentifier: "owner@example.test",
        isGroup: false,
        sessionKey: "chat:any;-;owner@example.test",
        sendTarget: { kind: "chat_guid", value: "any;-;owner@example.test" },
        participantHandles: [],
      },
      text: "you there?",
      textForAgent: "you there?",
      attachments: [],
      hasPayloadData: false,
      requiresRepair: false,
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const first = await bluebubbles.recoverCapturedBlueBubblesInboundMessages()

    expect(first).toEqual(expect.objectContaining({ recovered: 1, failed: 0 }))
    expect(mocks.runAgent).toHaveBeenCalledTimes(1)
    expect(mocks.runAgent).toHaveBeenCalledWith(
      expect.arrayContaining([
        expect.objectContaining({
          role: "user",
          content: expect.stringContaining("you there?"),
        }),
      ]),
      expect.any(Object),
      "bluebubbles",
      expect.any(AbortSignal),
      expect.any(Object),
    )
  })

  it("keeps pre-v1 backlog mutations audit-only instead of hydrating them", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)

    const { recordBlueBubblesMutation } = await import("../../../senses/bluebubbles/mutation-log")
    recordBlueBubblesMutation("testagent", {
      kind: "mutation",
      eventType: "updated-message",
      mutationType: "delivery",
      messageGuid: "pending-message-guid",
      timestamp: Date.parse("2026-03-11T18:16:00.000Z"),
      fromMe: false,
      sender: {
        provider: "imessage-handle",
        externalId: "owner@example.test",
        rawId: "owner@example.test",
        displayName: "owner@example.test",
      },
      chat: {
        chatGuid: "any;-;owner@example.test",
        chatIdentifier: "owner@example.test",
        isGroup: false,
        sessionKey: "chat:any;-;owner@example.test",
        sendTarget: { kind: "chat_guid", value: "any;-;owner@example.test" },
        participantHandles: [],
      },
      shouldNotifyAgent: false,
      textForAgent: "message marked as delivered",
      requiresRepair: false,
    })
    mocks.repairEvent.mockResolvedValueOnce({
      kind: "mutation",
      eventType: "updated-message",
      mutationType: "delivery",
      messageGuid: "pending-message-guid",
      timestamp: Date.parse("2026-03-11T18:16:00.000Z"),
      fromMe: false,
      sender: {
        provider: "imessage-handle",
        externalId: "owner@example.test",
        rawId: "owner@example.test",
        displayName: "owner@example.test",
      },
      chat: {
        chatGuid: "any;-;owner@example.test",
        chatIdentifier: "owner@example.test",
        isGroup: false,
        sessionKey: "chat:any;-;owner@example.test",
        sendTarget: { kind: "chat_guid", value: "any;-;owner@example.test" },
        participantHandles: [],
      },
      shouldNotifyAgent: false,
      textForAgent: "message marked as delivered",
      requiresRepair: false,
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.recoverMissedBlueBubblesMessages()

    expect(result).toEqual(expect.objectContaining({ recovered: 0, skipped: 1, pending: 0, failed: 0 }))
    expect(mocks.repairEvent).not.toHaveBeenCalled()
    expect(mocks.runAgent).not.toHaveBeenCalled()
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(
      expect.objectContaining({
        event: "senses.bluebubbles_legacy_recovery_blocked",
        meta: expect.objectContaining({ actorPresent: false }),
      }),
    )
  })

  it("does not invoke repair for a broken pre-v1 backlog row", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)

    const { recordBlueBubblesMutation } = await import("../../../senses/bluebubbles/mutation-log")
    recordBlueBubblesMutation("testagent", {
      kind: "mutation",
      eventType: "updated-message",
      mutationType: "read",
      messageGuid: "broken-message-guid",
      timestamp: Date.parse("2026-03-11T18:17:00.000Z"),
      fromMe: false,
      sender: {
        provider: "imessage-handle",
        externalId: "owner@example.test",
        rawId: "owner@example.test",
        displayName: "owner@example.test",
      },
      chat: {
        chatGuid: "any;-;owner@example.test",
        chatIdentifier: "owner@example.test",
        isGroup: false,
        sessionKey: "chat:any;-;owner@example.test",
        sendTarget: { kind: "chat_guid", value: "any;-;owner@example.test" },
        participantHandles: [],
      },
      shouldNotifyAgent: false,
      textForAgent: "message marked as read",
      requiresRepair: false,
    })
    mocks.repairEvent.mockRejectedValueOnce(new Error("repair exploded"))

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.recoverMissedBlueBubblesMessages()

    expect(result).toEqual(expect.objectContaining({ recovered: 0, skipped: 1, pending: 0, failed: 0 }))
    expect(mocks.repairEvent).not.toHaveBeenCalled()
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(
      expect.objectContaining({
        event: "senses.bluebubbles_legacy_recovery_blocked",
        meta: expect.objectContaining({ actorPresent: false }),
      }),
    )
  })

  it("does not start timeout-prone turns for pre-v1 backlog rows", async () => {
    vi.useFakeTimers()
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)

    const { recordBlueBubblesMutation } = await import("../../../senses/bluebubbles/mutation-log")
    recordBlueBubblesMutation("testagent", {
      kind: "mutation",
      eventType: "updated-message",
      mutationType: "read",
      messageGuid: "mutation-timeout-guid",
      timestamp: Date.parse("2026-03-11T18:17:30.000Z"),
      fromMe: false,
      sender: {
        provider: "imessage-handle",
        externalId: "owner@example.test",
        rawId: "owner@example.test",
        displayName: "owner@example.test",
      },
      chat: {
        chatGuid: "any;-;owner@example.test",
        chatIdentifier: "owner@example.test",
        isGroup: false,
        sessionKey: "chat:any;-;owner@example.test",
        sendTarget: { kind: "chat_guid", value: "any;-;owner@example.test" },
        participantHandles: [],
      },
      shouldNotifyAgent: false,
      textForAgent: "message marked as read",
      requiresRepair: false,
    })
    mocks.repairEvent.mockResolvedValueOnce(makeCatchUpMessage({
      messageGuid: "mutation-timeout-guid",
      textForAgent: "mutation timeout should stay pending",
    }))
    mocks.handleInboundTurn.mockImplementationOnce(rejectWhenTurnAborts)

    const bluebubbles = await import("../../../senses/bluebubbles")
    const recovery = bluebubbles.recoverMissedBlueBubblesMessages()
    for (let attempt = 0; attempt < 10 && mocks.handleInboundTurn.mock.calls.length === 0; attempt++) {
      await vi.advanceTimersByTimeAsync(0)
      await flushAsyncWork()
    }

    await vi.advanceTimersByTimeAsync(600_000)
    const result = await recovery

    expect(result).toEqual(expect.objectContaining({ recovered: 0, skipped: 1, pending: 0, failed: 0 }))
    expect(mocks.repairEvent).not.toHaveBeenCalled()
    expect(mocks.handleInboundTurn).not.toHaveBeenCalled()
    const { getBlueBubblesProcessedLogPath, hasProcessedBlueBubblesMessage } = await import("../../../senses/bluebubbles/processed-log")
    expect(hasProcessedBlueBubblesMessage("testagent", "chat:any;-;owner@example.test", "mutation-timeout-guid")).toBe(false)
    const processedLogPath = getBlueBubblesProcessedLogPath("testagent", "chat:any;-;owner@example.test")
    const processedLog = fs.existsSync(processedLogPath) ? fs.readFileSync(processedLogPath, "utf-8") : ""
    expect(processedLog).not.toContain("\"messageGuid\":\"mutation-timeout-guid\"")
    const queued = await bluebubbles.recoverQueuedBlueBubblesMessages()
    expect(queued).toEqual(expect.objectContaining({ recovered: 0, failed: 0, pendingRecoveryCount: 0 }))
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_legacy_recovery_blocked",
      meta: expect.objectContaining({ actorPresent: false }),
    }))
  })

  it("does not expose pre-v1 rows to alternate-realm timeout errors", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)

    const { recordBlueBubblesMutation } = await import("../../../senses/bluebubbles/mutation-log")
    recordBlueBubblesMutation("testagent", {
      kind: "mutation",
      eventType: "updated-message",
      mutationType: "read",
      messageGuid: "mutation-named-timeout-guid",
      timestamp: Date.parse("2026-03-11T18:17:45.000Z"),
      fromMe: false,
      sender: {
        provider: "imessage-handle",
        externalId: "owner@example.test",
        rawId: "owner@example.test",
        displayName: "owner@example.test",
      },
      chat: {
        chatGuid: "any;-;owner@example.test",
        chatIdentifier: "owner@example.test",
        isGroup: false,
        sessionKey: "chat:any;-;owner@example.test",
        sendTarget: { kind: "chat_guid", value: "any;-;owner@example.test" },
        participantHandles: [],
      },
      shouldNotifyAgent: false,
      textForAgent: "message marked as read",
      requiresRepair: false,
    })
    mocks.repairEvent.mockResolvedValueOnce(makeCatchUpMessage({
      messageGuid: "mutation-named-timeout-guid",
      textForAgent: "named timeout should stay pending",
    }))
    const timeoutError = new Error("bluebubbles recovery turn timed out after 600000ms")
    timeoutError.name = "BlueBubblesRecoveryTurnTimeoutError"
    mocks.handleInboundTurn.mockRejectedValueOnce(timeoutError)

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.recoverMissedBlueBubblesMessages()

    expect(result).toEqual(expect.objectContaining({ recovered: 0, skipped: 1, pending: 0, failed: 0 }))
    expect(mocks.repairEvent).not.toHaveBeenCalled()
    expect(mocks.handleInboundTurn).not.toHaveBeenCalled()
    const { getBlueBubblesProcessedLogPath, hasProcessedBlueBubblesMessage } = await import("../../../senses/bluebubbles/processed-log")
    expect(hasProcessedBlueBubblesMessage("testagent", "chat:any;-;owner@example.test", "mutation-named-timeout-guid")).toBe(false)
    const processedLogPath = getBlueBubblesProcessedLogPath("testagent", "chat:any;-;owner@example.test")
    const processedLog = fs.existsSync(processedLogPath) ? fs.readFileSync(processedLogPath, "utf-8") : ""
    expect(processedLog).not.toContain("\"messageGuid\":\"mutation-named-timeout-guid\"")
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_legacy_recovery_blocked",
      meta: expect.objectContaining({ actorPresent: false }),
    }))
  })

  it("does not emit a backlog recovery completion event when no recovery candidates exist", async () => {
    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.recoverMissedBlueBubblesMessages()

    expect(result).toEqual({ recovered: 0, skipped: 0, pending: 0, failed: 0 })
    expect(mocks.emitNervesEvent).not.toHaveBeenCalledWith(
      expect.objectContaining({
        event: "senses.bluebubbles_recovery_complete",
      }),
    )
  })

  it("catches up recent upstream messages after BlueBubbles recovers from an outage", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)

    mocks.listRecentMessages.mockResolvedValueOnce([
      makeCatchUpMessage({
        messageGuid: "upstream-missed-guid",
        timestamp: Date.now() - 60_000,
        textForAgent: "did this arrive while bluebubbles was down?",
      }),
    ])

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.catchUpMissedBlueBubblesMessages({}, {
      upstreamStatus: "error",
      detail: "Cannot reach BlueBubbles",
      lastCheckedAt: new Date().toISOString(),
      pendingRecoveryCount: 0,
    })

    expect(result).toEqual(expect.objectContaining({
      inspected: 1,
      recovered: 1,
      skipped: 0,
      failed: 0,
      lastRecoveredMessageGuid: "upstream-missed-guid",
    }))
    expect(mocks.runAgent).toHaveBeenCalledWith(
      expect.arrayContaining([
        expect.objectContaining({
          role: "user",
          content: expect.stringContaining("did this arrive while bluebubbles was down?"),
        }),
      ]),
      expect.any(Object),
      "bluebubbles",
      expect.any(AbortSignal),
      expect.any(Object),
    )

    const { getBlueBubblesInboundLogPath } = await import("../../../senses/bluebubbles/inbound-log")
    const logPath = getBlueBubblesInboundLogPath("testagent", "chat:any;-;owner@example.test")
    const lines = fs.readFileSync(logPath, "utf-8").trim().split("\n")
    expect(JSON.parse(lines[0] ?? "{}")).toEqual(expect.objectContaining({
      messageGuid: "upstream-missed-guid",
      source: "upstream-catchup",
    }))
  })

  it("reserves every eligible catch-up observation before awaiting the first recovered turn", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    const now = Date.now()
    const releaseFirstRepair = createDeferred<void>()
    mocks.listRecentMessages.mockResolvedValueOnce([
      makeCatchUpMessage({
        messageGuid: "catchup-batch-newer",
        timestamp: now - 1_000,
        textForAgent: "second recovered observation",
      }),
      makeCatchUpMessage({
        messageGuid: "catchup-batch-older",
        timestamp: now - 2_000,
        textForAgent: "first recovered observation",
      }),
    ])
    mocks.repairEvent.mockImplementationOnce(async (event: unknown) => {
      await releaseFirstRepair.promise
      return event
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const latestTurns = await import("../../../senses/bluebubbles/latest-turn")
    const recovery = bluebubbles.catchUpMissedBlueBubblesMessages({}, {
      upstreamStatus: "error",
      detail: "previous outage",
      lastCheckedAt: new Date(now - 10_000).toISOString(),
      pendingRecoveryCount: 0,
    })
    await waitFor(() => mocks.repairEvent.mock.calls.length === 1)

    const newerReservation = latestTurns.reserveObservation({
      chatGuid: "any;-;owner@example.test",
      chatIdentifier: "owner@example.test",
    })
    const newerPromotion = latestTurns.promote(newerReservation, {
      chatGuid: "any;-;owner@example.test",
      chatIdentifier: "owner@example.test",
    })
    if (newerPromotion.status !== "promoted") throw new Error("expected newer promotion")
    releaseFirstRepair.resolve()

    await expect(recovery).resolves.toEqual({
      inspected: 2,
      recovered: 0,
      skipped: 2,
      failed: 0,
    })
    expect(latestTurns.isCurrent(newerPromotion.capability)).toBe(true)
    expect(newerPromotion.capability.signal.aborted).toBe(false)
    expect(mocks.repairEvent).toHaveBeenCalledTimes(2)
    expect(mocks.sendText).not.toHaveBeenCalled()
    latestTurns.finish(newerPromotion.capability)
  })

  it("keeps a later same-chat batch fence while an unrelated recovery row is stalled", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    const now = Date.now()
    const sameChat = makeCatchUpMessage({
      messageGuid: "catchup-same-chat-fence",
      timestamp: now - 2_000,
      textForAgent: "same-chat recovery observation",
    })
    const unrelatedBase = makeCatchUpMessage({
      messageGuid: "catchup-unrelated-stall",
      timestamp: now - 1_000,
      textForAgent: "unrelated recovery observation",
    })
    const unrelated = {
      ...unrelatedBase,
      chat: {
        ...unrelatedBase.chat,
        chatGuid: "any;-;other@example.test",
        chatIdentifier: "other@example.test",
        sessionKey: "chat:any;-;other@example.test",
        sendTarget: { kind: "chat_guid" as const, value: "any;-;other@example.test" },
      },
    }
    mocks.listRecentMessages.mockResolvedValueOnce([unrelated, sameChat])
    const releaseSameChatRepair = createDeferred<void>()
    mocks.repairEvent.mockImplementation(async (event: any) => {
      if (event.messageGuid === sameChat.messageGuid) await releaseSameChatRepair.promise
      return event
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const latestTurns = await import("../../../senses/bluebubbles/latest-turn")
    const activeReservation = latestTurns.reserveObservation({
      chatGuid: sameChat.chat.chatGuid,
      chatIdentifier: sameChat.chat.chatIdentifier,
    })
    const activePromotion = latestTurns.promote(activeReservation, {
      chatGuid: sameChat.chat.chatGuid,
      chatIdentifier: sameChat.chat.chatIdentifier,
    })
    if (activePromotion.status !== "promoted") throw new Error("expected active promotion")

    const recovery = bluebubbles.catchUpMissedBlueBubblesMessages({}, {
      upstreamStatus: "error",
      detail: "previous outage",
      lastCheckedAt: new Date(now - 10_000).toISOString(),
      pendingRecoveryCount: 0,
    })
    await waitFor(() => mocks.repairEvent.mock.calls.length === 2)
    await waitFor(() => mocks.sendText.mock.calls.length === 1)

    let admissionSettled = false
    const admission = latestTurns.awaitDeliveryAdmission(activePromotion.capability).then((value) => {
      admissionSettled = true
      return value
    })
    await flushAsyncWork()
    expect(admissionSettled).toBe(false)

    releaseSameChatRepair.resolve()

    const recoveryResult = await recovery
    expect(recoveryResult).toEqual({
      inspected: 2,
      recovered: 2,
      skipped: 0,
      failed: 0,
      lastRecoveredMessageGuid: "catchup-unrelated-stall",
    })
    await expect(admission).resolves.toBe(false)
    expect(activePromotion.capability.signal.aborted).toBe(true)
    expect(mocks.sendText).toHaveBeenCalledTimes(2)
  })

  it("clears the observation fence when catch-up semantic capture throws", async () => {
    mocks.listRecentMessages.mockResolvedValueOnce([
      makeCatchUpMessage({
        messageGuid: "catchup-capture-failure",
        timestamp: Date.now() - 60_000,
        textForAgent: "capture this after an outage",
      }),
    ])
    mocks.writeSemanticCapture.mockImplementationOnce(() => {
      throw new Error("catch-up capture unavailable")
    })
    const bluebubbles = await import("../../../senses/bluebubbles")

    await expect(bluebubbles.catchUpMissedBlueBubblesMessages({}, {
      upstreamStatus: "error",
      detail: "previous outage",
      pendingRecoveryCount: 0,
    })).resolves.toEqual(expect.objectContaining({
      inspected: 1,
      recovered: 0,
      skipped: 0,
      failed: 1,
    }))

    const followup = {
      ...dmTopLevelPayload,
      data: {
        ...dmTopLevelPayload.data,
        guid: "AFTER-CATCHUP-CAPTURE-FAILURE",
        text: "the next same-chat turn still runs",
      },
    }
    await expect(bluebubbles.handleBlueBubblesEvent(followup)).resolves.toEqual(
      expect.objectContaining({ handled: true, notifiedAgent: true }),
    )
    expect(mocks.handleInboundTurn).toHaveBeenCalledTimes(1)
  })

  it("continues paginating catch-up until the upstream backlog is drained", async () => {
    const tempAgentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(tempAgentRoot)
    const now = Date.now()
    const firstPage = Array.from({ length: 50 }, (_, index) => makeCatchUpMessage({
      messageGuid: index < 2 ? "page-one-duplicate" : `page-one-from-me-${index}`,
      timestamp: now - index,
      fromMe: true,
    }))
    const recovered = makeCatchUpMessage({
      messageGuid: "page-two-inbound",
      timestamp: now - 1_000,
      textForAgent: "second page should still be drained",
    })
    mocks.listRecentMessages
      .mockResolvedValueOnce(firstPage)
      .mockResolvedValueOnce([recovered])

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.catchUpMissedBlueBubblesMessages({}, {
      upstreamStatus: "error",
      detail: "down",
      pendingRecoveryCount: 0,
    })

    expect(mocks.listRecentMessages).toHaveBeenNthCalledWith(1, {
      limit: 50,
      offset: 0,
      beforeTimestamp: expect.any(Number),
    })
    expect(mocks.listRecentMessages).toHaveBeenNthCalledWith(2, {
      limit: 50,
      offset: 50,
      beforeTimestamp: expect.any(Number),
    })
    expect(mocks.listRecentMessages.mock.calls[1]?.[0]?.beforeTimestamp)
      .toBe(mocks.listRecentMessages.mock.calls[0]?.[0]?.beforeTimestamp)
    expect(result).toEqual(expect.objectContaining({
      inspected: 50,
      recovered: 1,
      skipped: 49,
      failed: 0,
      lastRecoveredMessageGuid: "page-two-inbound",
    }))
    expect(mocks.runAgent).toHaveBeenCalledTimes(1)
    expect(mocks.runAgent).toHaveBeenCalledWith(
      expect.arrayContaining([
        expect.objectContaining({
          role: "user",
          content: expect.stringContaining("second page should still be drained"),
        }),
      ]),
      expect.any(Object),
      "bluebubbles",
      expect.any(AbortSignal),
      expect.any(Object),
    )
  })

  it("keeps a live turn causally newer than a catch-up page still being fetched", async () => {
    const tempAgentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(tempAgentRoot)
    const now = Date.now()
    const firstPage = Array.from({ length: 50 }, (_, index) => makeCatchUpMessage({
      messageGuid: `page-race-old-${index}`,
      timestamp: now - 1_000 - index,
      textForAgent: `old page observation ${index}`,
    }))
    const releaseSecondPage = createDeferred<ReturnType<typeof makeCatchUpMessage>[]>()
    mocks.listRecentMessages
      .mockResolvedValueOnce(firstPage)
      .mockImplementationOnce(async () => await releaseSecondPage.promise)

    const bluebubbles = await import("../../../senses/bluebubbles")
    const latestTurns = await import("../../../senses/bluebubbles/latest-turn")
    const recovery = bluebubbles.catchUpMissedBlueBubblesMessages({}, {
      upstreamStatus: "error",
      detail: "down",
      lastCheckedAt: new Date(now - 10_000).toISOString(),
      pendingRecoveryCount: 0,
    })
    await waitFor(() => mocks.listRecentMessages.mock.calls.length === 2)

    const liveReservation = latestTurns.reserveObservation({
      chatGuid: "any;-;owner@example.test",
      chatIdentifier: "owner@example.test",
    })
    const livePromotion = latestTurns.promote(liveReservation, {
      chatGuid: "any;-;owner@example.test",
      chatIdentifier: "owner@example.test",
    })
    if (livePromotion.status !== "promoted") throw new Error("expected live promotion")
    releaseSecondPage.resolve([])

    await expect(recovery).resolves.toEqual({
      inspected: 50,
      recovered: 0,
      skipped: 50,
      failed: 0,
    })
    expect(latestTurns.isCurrent(livePromotion.capability)).toBe(true)
    expect(livePromotion.capability.signal.aborted).toBe(false)
    expect(mocks.sendText).not.toHaveBeenCalled()
    latestTurns.finish(livePromotion.capability)
  })

  it("does not let delayed runtime sync queue an observation ahead of a newer live turn", async () => {
    const tempAgentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(tempAgentRoot)
    const now = Date.now()
    const releaseQuery = createDeferred<ReturnType<typeof makeCatchUpMessage>[]>()
    mocks.listRecentMessages.mockImplementationOnce(async () => await releaseQuery.promise)

    const bluebubbles = await import("../../../senses/bluebubbles")
    const latestTurns = await import("../../../senses/bluebubbles/latest-turn")
    const sync = bluebubbles.catchUpMissedBlueBubblesMessages({}, {
      upstreamStatus: "error",
      detail: "down",
      lastCheckedAt: new Date(now - 10_000).toISOString(),
      pendingRecoveryCount: 0,
    }, { processTurns: false })
    await waitFor(() => mocks.listRecentMessages.mock.calls.length === 1)

    const liveReservation = latestTurns.reserveObservation({
      chatGuid: "any;-;owner@example.test",
      chatIdentifier: "owner@example.test",
    })
    const livePromotion = latestTurns.promote(liveReservation, {
      chatGuid: "any;-;owner@example.test",
      chatIdentifier: "owner@example.test",
    })
    if (livePromotion.status !== "promoted") throw new Error("expected live promotion")
    releaseQuery.resolve([makeCatchUpMessage({
      messageGuid: "RUNTIME-SYNC-BEFORE-LIVE",
      timestamp: now - 1_000,
    })])

    await expect(sync).resolves.toEqual({
      inspected: 1,
      recovered: 0,
      skipped: 0,
      failed: 0,
      queued: 1,
    })
    expect(latestTurns.isCurrent(livePromotion.capability)).toBe(true)
    expect(livePromotion.capability.signal.aborted).toBe(false)
    expect(mocks.sendText).not.toHaveBeenCalled()
    latestTurns.finish(livePromotion.capability)
  })

  it("binds a preallocated catch-up range to the upstream snapshot that existed at reservation", async () => {
    vi.useFakeTimers()
    vi.setSystemTime(new Date("2026-08-13T12:00:00.000Z"))
    const startupHealth = createDeferred<void>()
    mocks.checkHealth.mockReturnValueOnce(startupHealth.promise)
    const postSnapshot = makeCatchUpMessage({
      messageGuid: "POST-SNAPSHOT-WITH-MISSED-WEBHOOK",
      timestamp: Date.now() + 100,
      textForAgent: "created after the startup observation range",
    })
    // A defensive client-side guard must preserve the snapshot even if an
    // upstream implementation returns a row newer than its `before` bound.
    mocks.listRecentMessages.mockResolvedValueOnce([postSnapshot])
    const closableServer = createClosableServer()
    mocks.createServer.mockReturnValue(closableServer.server as any)

    const bluebubbles = await import("../../../senses/bluebubbles")
    bluebubbles.startBlueBubblesApp()
    startupHealth.resolve()
    await flushAsyncWork()

    expect(mocks.listRecentMessages).toHaveBeenCalledWith(expect.objectContaining({
      beforeTimestamp: expect.any(Number),
    }))
    expect(mocks.writeSemanticCapture.mock.calls.some((call: unknown[]) => (
      call[1]?.event?.eventGuid === "POST-SNAPSHOT-WITH-MISSED-WEBHOOK"
    ))).toBe(false)
    closableServer.close()
  })

  it("observes an active live generation during runtime sync without suspending it", async () => {
    const tempAgentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(tempAgentRoot)
    const now = Date.now()
    const payload = {
      ...dmTopLevelPayload,
      data: {
        ...dmTopLevelPayload.data,
        guid: "RUNTIME-SYNC-DUPLICATE-ACTIVE",
        text: "one active observation",
        dateCreated: now,
      },
    }
    const { normalizeBlueBubblesEvent } = await import("../../../senses/bluebubbles/model")
    const normalized = normalizeBlueBubblesEvent(payload)
    if (normalized.kind !== "message") throw new Error("expected message")
    mocks.listRecentMessages.mockResolvedValueOnce([normalized])
    const releaseRepair = createDeferred<void>()
    mocks.repairEvent.mockImplementationOnce(async (event: unknown) => {
      await releaseRepair.promise
      return event
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const live = bluebubbles.handleBlueBubblesEvent(payload)
    await waitFor(() => mocks.repairEvent.mock.calls.length === 1)
    const sync = await bluebubbles.catchUpMissedBlueBubblesMessages({}, {
      upstreamStatus: "error",
      detail: "down",
      lastCheckedAt: new Date(now - 10_000).toISOString(),
      pendingRecoveryCount: 0,
    }, { processTurns: false })

    expect(sync).toEqual({ inspected: 1, recovered: 0, skipped: 1, failed: 0 })
    releaseRepair.resolve()
    await expect(live).resolves.toEqual(expect.objectContaining({ notifiedAgent: true }))
    expect(mocks.sendText).toHaveBeenCalledTimes(1)
  })

  it("does not let runtime sync of an already-answered message hold a newer reply in the same chat", async () => {
    // 2026-11-22: runtime sync re-saw a message that already had an outcome,
    // fenced it again, and Slugger's next reply in that chat waited forever.
    const tempAgentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(tempAgentRoot)
    const now = Date.now()
    const answeredPayload = {
      ...dmTopLevelPayload,
      data: { ...dmTopLevelPayload.data, guid: "ANSWERED-BEFORE-SYNC", text: "testing 12", dateCreated: now - 5_000 },
    }
    const livePayload = {
      ...dmTopLevelPayload,
      data: { ...dmTopLevelPayload.data, guid: "LIVE-AFTER-ANSWERED", text: "are you there", dateCreated: now - 1_000 },
    }
    const { normalizeBlueBubblesEvent } = await import("../../../senses/bluebubbles/model")
    const answered = normalizeBlueBubblesEvent(answeredPayload)
    if (answered.kind !== "message") throw new Error("expected message")

    const bluebubbles = await import("../../../senses/bluebubbles")
    await expect(bluebubbles.handleBlueBubblesEvent(answeredPayload)).resolves.toEqual(expect.objectContaining({
      notifiedAgent: true,
    }))
    expect(mocks.sendText).toHaveBeenCalledTimes(1)

    const releaseRepair = createDeferred<void>()
    mocks.repairEvent.mockImplementationOnce(async (event: unknown) => {
      await releaseRepair.promise
      return event
    })
    const live = bluebubbles.handleBlueBubblesEvent(livePayload)
    await waitFor(() => mocks.repairEvent.mock.calls.length === 2)

    mocks.listRecentMessages.mockResolvedValueOnce([answered])
    const sync = await bluebubbles.catchUpMissedBlueBubblesMessages({}, {
      upstreamStatus: "ok",
      detail: "upstream reachable",
      lastCheckedAt: new Date(now - 10_000).toISOString(),
      pendingRecoveryCount: 0,
    }, { processTurns: false })
    expect(sync).toEqual(expect.objectContaining({ skipped: 1, failed: 0 }))
    expect(bluebubbles.auditBlueBubblesObservationOwnership(new Set())).toEqual([])

    releaseRepair.resolve()
    await expect(live).resolves.toEqual(expect.objectContaining({ notifiedAgent: true }))
    expect(mocks.sendText).toHaveBeenCalledTimes(2)
  })

  it("counts a missed message that runtime sync left for recovery as owned only while it is still pending", async () => {
    const tempAgentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(tempAgentRoot)
    const now = Date.now()
    mocks.listRecentMessages.mockResolvedValueOnce([makeCatchUpMessage({
      messageGuid: "MISSED-FOR-OWNERSHIP-AUDIT",
      timestamp: now - 1_000,
    })])

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.catchUpMissedBlueBubblesMessages({}, {
      upstreamStatus: "ok",
      detail: "upstream reachable",
      lastCheckedAt: new Date(now - 10_000).toISOString(),
      pendingRecoveryCount: 0,
    }, { processTurns: false })

    const pending = new Set<string>(mocks.listPendingSemanticCaptures("testagent").map((capture: any) => capture.keyHash))
    expect(pending.size).toBe(1)
    expect(bluebubbles.auditBlueBubblesObservationOwnership(pending)).toEqual([])
    expect(bluebubbles.auditBlueBubblesObservationOwnership(new Set())).toHaveLength(1)
  })

  it("counts a webhook's reservation as owned while the webhook is still capturing it", async () => {
    const tempAgentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(tempAgentRoot)
    const bluebubbles = await import("../../../senses/bluebubbles")
    const latestTurns = await import("../../../senses/bluebubbles/latest-turn")
    let duringCapture: unknown[] | undefined
    const defaultWrite = mocks.writeSemanticCapture.getMockImplementation()!
    mocks.writeSemanticCapture.mockImplementationOnce((...args: any[]) => {
      expect(latestTurns.listPendingObservationsForAudit()).toHaveLength(1)
      duringCapture = bluebubbles.auditBlueBubblesObservationOwnership(new Set())
      return defaultWrite(...args)
    })

    await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)

    expect(duringCapture).toEqual([])
    const orphan = latestTurns.reserveObservation({ chatGuid: "any;-;owner@example.test", chatIdentifier: "owner@example.test" })
    expect(bluebubbles.auditBlueBubblesObservationOwnership(new Set())).toEqual([orphan])
    latestTurns.clearPending(orphan)
  })

  it("hands the turn every message of a burst, the link included, each on its own line (Slugger, 2026-11-29)", async () => {
    // 2026-11-29 18:00:43Z: Ari sent three texts in a burst. The link needed a repair fetch for its preview, the plain
    // text after it took the chat first, and the link never reached the session; the other two reached the model as
    // "small size^from rach". These are the exact three messages.
    const LINK = "https://izakov.diamonds/collections/chai/products/14k-gold-hebrew-chai-baguette-diamond-necklace-charm"
    const burst = [
      { guid: "954BCA81-17CD-4385-87F0-3BDD79D779A2", text: "next piece of jewelry on my wishlist: small size" },
      { guid: "197C844A-A655-4721-B88A-0D935FBA2BC4", text: LINK, link: true },
      { guid: "F785B5B4-75DF-4E68-8DC2-1A9A2AEA6B2F", text: "^from rach :) have a good spot to note this?" },
    ]
    const payloads = burst.map((message, index) => ({
      ...dmTopLevelPayload,
      data: {
        ...dmTopLevelPayload.data,
        guid: message.guid,
        text: message.text,
        dateCreated: Date.parse("2026-11-29T18:00:43.000Z") + index * 500,
        ...(message.link ? { hasPayloadData: true, balloonBundleId: "com.apple.messages.URLBalloonProvider" } : {}),
      },
    }))
    let stored: any[] | null = null
    mocks.saveSession.mockImplementation((_path: string, messages: any[]) => { stored = structuredClone(messages) })
    mocks.loadSession.mockImplementation(() => (stored ? { messages: structuredClone(stored) } : null))
    const linkRepair = createDeferred<void>()
    mocks.repairEvent.mockImplementation(async (event: any) => {
      if (event.messageGuid === burst[1]!.guid) await linkRepair.promise
      return event
    })
    // The first text's turn is still working when the rest arrive; the newest one supersedes it.
    mocks.runAgent.mockImplementationOnce(async (_messages: any, _callbacks: any, _channel: any, signal: AbortSignal) => {
      await new Promise((resolve) => signal.addEventListener("abort", resolve, { once: true }))
      return { outcome: "aborted" }
    })
    const bluebubbles = await import("../../../senses/bluebubbles")

    const first = bluebubbles.handleBlueBubblesEvent(payloads[0])
    await waitFor(() => mocks.runAgent.mock.calls.length === 1)
    const link = bluebubbles.handleBlueBubblesEvent(payloads[1])
    await waitFor(() => mocks.repairEvent.mock.calls.some(([event]: any[]) => event.messageGuid === burst[1]!.guid))
    const last = bluebubbles.handleBlueBubblesEvent(payloads[2])
    // The plain text needs no fetch, so it is ready while the link is still being repaired.
    await waitFor(() => mocks.repairEvent.mock.calls.some(([event]: any[]) => event.messageGuid === burst[2]!.guid))
    for (let tick = 0; tick < 20; tick++) await new Promise((resolve) => setTimeout(resolve, 0))
    linkRepair.resolve()
    const results = await Promise.all([first, link, last])

    expect(results.map((result) => result.reason ?? "answered")).toEqual(["superseded", "superseded", "answered"])
    expect(mocks.runAgent).toHaveBeenCalledTimes(2)
    const [turnMessages, , , , turnOptions] = mocks.runAgent.mock.calls[1]!
    const userTexts = turnMessages.filter((message: any) => message.role === "user").map((message: any) => message.content)
    const expectedLines = [burst[0]!.text, `${LINK}\n[link preview attached]`, burst[2]!.text]
    expect(userTexts).toEqual(expectedLines)
    expect(turnOptions.orientationFrame.currentUserSpeech).toEqual(expectedLines)
    // What the provider is sent: one user turn, each message on its own line, never run together.
    const { joinAdjacentUserMessages } = await vi.importActual<typeof import("../../../heart/core")>("../../../heart/core")
    const sent = joinAdjacentUserMessages(turnMessages).filter((message) => message.role === "user")
    expect(sent.map((message) => message.content)).toEqual([expectedLines.join("\n")])
    expect(String(sent[0]!.content)).toContain(LINK)
    expect(String(sent[0]!.content)).not.toContain("small size^from rach")
  })

  it("closes a live text as superseded when recovery took the chat for a newer message while it was being repaired", async () => {
    const repair = createDeferred<void>()
    mocks.repairEvent.mockImplementationOnce(async (event: unknown) => {
      await repair.promise
      return event
    })
    const chat = { chatGuid: "any;-;owner@example.test", chatIdentifier: "owner@example.test" }
    const bluebubbles = await import("../../../senses/bluebubbles")
    const latestTurns = await import("../../../senses/bluebubbles/latest-turn")

    const older = bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)
    await waitFor(() => mocks.repairEvent.mock.calls.length === 1)
    // Recovery is not a live arrival, so it does not wait; it takes the chat for a newer message.
    const newer = latestTurns.reserveObservation(chat)
    const promotion = latestTurns.promote(newer, chat)
    if (promotion.status !== "promoted") throw new Error("expected the newer message to take the chat")
    repair.resolve()

    await expect(older).resolves.toEqual(expect.objectContaining({ handled: true, notifiedAgent: false, reason: "superseded" }))
    expect(mocks.runAgent).not.toHaveBeenCalled()
    expect(latestTurns.isCurrent(promotion.capability)).toBe(true)
    latestTurns.finish(promotion.capability)
  })

  it("sends the reply to the second of two quick texts when the context fetch fails and runtime sync re-reads both", async () => {
    // 2026-11-22 20:51Z and 22:03Z: two texts 24 s apart, the first superseded,
    // the context fetch failed, and the second reply never went out.
    const tempAgentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(tempAgentRoot)
    const now = Date.now()
    const firstPayload = {
      ...dmTopLevelPayload,
      data: { ...dmTopLevelPayload.data, guid: "QUICK-TEXT-FIRST", text: "can you check the sign-in", dateCreated: now - 24_000 },
    }
    const secondPayload = {
      ...dmTopLevelPayload,
      data: { ...dmTopLevelPayload.data, guid: "QUICK-TEXT-SECOND", text: "it is asking for a code", dateCreated: now },
    }
    const { normalizeBlueBubblesEvent } = await import("../../../senses/bluebubbles/model")
    const first = normalizeBlueBubblesEvent(firstPayload)
    const second = normalizeBlueBubblesEvent(secondPayload)
    const releaseFirstModel = createDeferred<void>()
    const releaseSecondModel = createDeferred<void>()
    mocks.runAgent
      .mockImplementationOnce(async (_messages: any, callbacks: any) => {
        callbacks.onModelStart()
        await releaseFirstModel.promise
        return { outcome: "settled", completion: { answer: "stale answer", intent: "complete" } }
      })
      .mockImplementationOnce(async (_messages: any, callbacks: any) => {
        callbacks.onModelStart()
        await releaseSecondModel.promise
        callbacks.onTextChunk("send me the code when it arrives")
        return { outcome: "settled", completion: { answer: "send me the code when it arrives", intent: "complete" } }
      })
    mocks.queryRecentMessagesWithMetadata.mockRejectedValue(new TypeError("fetch failed"))

    const bluebubbles = await import("../../../senses/bluebubbles")
    const firstHandling = bluebubbles.handleBlueBubblesEvent(firstPayload)
    await waitFor(() => mocks.runAgent.mock.calls.length === 1)
    const secondHandling = bluebubbles.handleBlueBubblesEvent(secondPayload)
    releaseFirstModel.resolve()
    await expect(firstHandling).resolves.toEqual(expect.objectContaining({ reason: "superseded" }))
    await waitFor(() => mocks.runAgent.mock.calls.length === 2)
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_context_packet_error",
      meta: expect.objectContaining({ reason: "fetch failed" }),
    }))

    mocks.listRecentMessages.mockResolvedValueOnce([second, first])
    await bluebubbles.catchUpMissedBlueBubblesMessages({}, {
      upstreamStatus: "ok",
      detail: "upstream reachable",
      lastCheckedAt: new Date(now - 60_000).toISOString(),
      pendingRecoveryCount: 0,
    }, { processTurns: false })
    expect(bluebubbles.auditBlueBubblesObservationOwnership(new Set())).toEqual([])

    releaseSecondModel.resolve()
    await expect(secondHandling).resolves.toEqual(expect.objectContaining({ notifiedAgent: true }))
    expect(mocks.sendText.mock.calls.map((call: any[]) => call[0]?.text)).toEqual(["send me the code when it arrives"])
  })

  it("marks a reply waiting for send permission as stalled, then gives up at the turn deadline and keeps the message pending", async () => {
    vi.useFakeTimers()
    const tempAgentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(tempAgentRoot)
    const latestTurns = await import("../../../senses/bluebubbles/latest-turn")
    let fence: ReturnType<typeof latestTurns.reserveObservation> | undefined
    mocks.runAgent.mockImplementationOnce(async (_messages: any, callbacks: any) => {
      callbacks.onModelStart()
      // A newer same-chat observation that nothing will ever settle.
      fence = latestTurns.reserveObservation({
        chatGuid: "any;-;owner@example.test",
        chatIdentifier: "owner@example.test",
      })
      callbacks.onTextChunk("got it")
      return { outcome: "settled", completion: { answer: "got it", intent: "complete" } }
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const handling = bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)
    for (let attempt = 0; attempt < 20 && !fence; attempt++) {
      await vi.advanceTimersByTimeAsync(0)
      await flushAsyncWork()
    }
    expect(fence).toBeDefined()

    await vi.advanceTimersByTimeAsync(61_000)
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_delivery_admission_stalled",
    }))
    const { snapshotBlueBubblesActiveTurns } = await import("../../../senses/bluebubbles/active-turns")
    expect(snapshotBlueBubblesActiveTurns("testagent", 5 * 60_000)).toEqual(expect.objectContaining({
      admissionStalledTurnCount: 1,
      stalledTurnCount: 1,
    }))

    await vi.advanceTimersByTimeAsync(600_000)
    await expect(handling).resolves.toEqual(expect.objectContaining({
      handled: true,
      notifiedAgent: false,
      reason: "turn_timeout",
    }))
    expect(mocks.sendText).not.toHaveBeenCalled()
    expect(mocks.listPendingSemanticCaptures("testagent")).toHaveLength(1)
    expect(snapshotBlueBubblesActiveTurns("testagent", 5 * 60_000)).toEqual(expect.objectContaining({
      activeTurnCount: 0,
      admissionStalledTurnCount: 0,
    }))
    latestTurns.clearPending(fence!)
  })

  it("gives up waiting to start a turn behind a fence nobody settles and keeps the message pending", async () => {
    vi.useFakeTimers()
    const tempAgentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(tempAgentRoot)
    const latestTurns = await import("../../../senses/bluebubbles/latest-turn")
    const releaseRepair = createDeferred<void>()
    mocks.repairEvent.mockImplementationOnce(async (event: unknown) => {
      await releaseRepair.promise
      return event
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const handling = bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)
    for (let attempt = 0; attempt < 20 && mocks.repairEvent.mock.calls.length === 0; attempt++) {
      await vi.advanceTimersByTimeAsync(0)
      await flushAsyncWork()
    }
    const fence = latestTurns.reserveObservation({
      chatGuid: "any;-;owner@example.test",
      chatIdentifier: "owner@example.test",
    })
    releaseRepair.resolve()

    await vi.advanceTimersByTimeAsync(600_000)
    await expect(handling).resolves.toEqual(expect.objectContaining({
      handled: true,
      notifiedAgent: false,
      reason: "delivery_admission_timeout",
    }))
    expect(mocks.runAgent).not.toHaveBeenCalled()
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_delivery_admission_timeout",
    }))
    expect(mocks.listPendingSemanticCaptures("testagent")).toHaveLength(1)
    latestTurns.clearPending(fence)
  })

  it("keeps the message pending when the turn deadline cancels a final send that never reached the transport", async () => {
    vi.useFakeTimers()
    const tempAgentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(tempAgentRoot)
    let sendStarted = false
    mocks.sendTextBeforeTransport.mockImplementationOnce((params: { signal?: AbortSignal }) => {
      sendStarted = true
      return new Promise((_resolve, reject) => {
        params.signal?.addEventListener("abort", () => reject(params.signal?.reason), { once: true })
      })
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const handling = bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)
    for (let attempt = 0; attempt < 20 && !sendStarted; attempt++) {
      await vi.advanceTimersByTimeAsync(0)
      await flushAsyncWork()
    }
    expect(sendStarted).toBe(true)

    await vi.advanceTimersByTimeAsync(600_000)
    await expect(handling).resolves.toEqual(expect.objectContaining({ notifiedAgent: false, reason: "turn_timeout" }))
    expect(mocks.sendText).not.toHaveBeenCalled()
    expect(mocks.listPendingSemanticCaptures("testagent")).toHaveLength(1)
  })

  it("stops waiting to start a turn when the sense shuts down, leaving the message pending", async () => {
    const tempAgentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(tempAgentRoot)
    mocks.listRecentMessages.mockResolvedValue([])
    const latestTurns = await import("../../../senses/bluebubbles/latest-turn")
    const releaseRepair = createDeferred<void>()
    mocks.repairEvent.mockImplementationOnce(async (event: unknown) => {
      await releaseRepair.promise
      return event
    })
    const closableServer = createClosableServer()
    mocks.createServer.mockReturnValue(closableServer.server as any)

    const bluebubbles = await import("../../../senses/bluebubbles")
    const server = bluebubbles.startBlueBubblesApp()
    const handler = mocks.createServer.mock.calls[0]?.[0] as (req: unknown, res: unknown) => Promise<void>
    void handler(createMockRequest("POST", "/bluebubbles-webhook?password=secret-token", dmTopLevelPayload), createMockResponse().res)
    await waitFor(() => mocks.repairEvent.mock.calls.length === 1)
    const fence = latestTurns.reserveObservation({
      chatGuid: "any;-;owner@example.test",
      chatIdentifier: "owner@example.test",
    })
    releaseRepair.resolve()
    await new Promise((resolve) => setTimeout(resolve, 20))

    await bluebubbles.stopBlueBubblesApp(server)
    expect(mocks.runAgent).not.toHaveBeenCalled()
    expect(mocks.listPendingSemanticCaptures("testagent")).toHaveLength(1)
    latestTurns.clearPending(fence)
  })

  it("stops the sense at once on shutdown, leaving an in-flight message pending for the next process", async () => {
    const tempAgentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(tempAgentRoot)
    mocks.listRecentMessages.mockResolvedValue([])
    mocks.handleInboundTurn.mockImplementationOnce(rejectWhenTurnAborts)
    const closableServer = createClosableServer()
    mocks.createServer.mockReturnValue(closableServer.server as any)

    const bluebubbles = await import("../../../senses/bluebubbles")
    const server = bluebubbles.startBlueBubblesApp()
    const handler = mocks.createServer.mock.calls[0]?.[0] as (req: unknown, res: unknown) => Promise<void>
    const response = createMockResponse()
    void handler(createMockRequest("POST", "/bluebubbles-webhook?password=secret-token", dmTopLevelPayload), response.res)
    await waitFor(() => mocks.handleInboundTurn.mock.calls.length === 1)

    await expect(bluebubbles.stopBlueBubblesApp(server)).resolves.toBeGreaterThanOrEqual(1)
    expect(mocks.sendText).not.toHaveBeenCalled()
    expect(mocks.listPendingSemanticCaptures("testagent")).toHaveLength(1)
    // A clean shutdown gives its attempt back: restarts alone never use up a message.
    const [pendingCapture] = mocks.listPendingSemanticCaptures("testagent")
    expect(openTurnAttempts(tempAgentRoot, "bluebubbles").get(pendingCapture.keyHash)?.attempts).toBe(0)
    await expect(bluebubbles.stopBlueBubblesApp(server)).resolves.toBe(0)
  })

  it("records a turn that already spoke when shutdown stopped it, so the next process does not repeat it", async () => {
    const tempAgentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(tempAgentRoot)
    mocks.listRecentMessages.mockResolvedValue([])
    mocks.handleInboundTurn.mockImplementationOnce(async (input: any) => {
      input.callbacks.onModelStart()
      input.callbacks.onTextChunk("checking on that now")
      await input.callbacks.flushNow()
      return rejectWhenTurnAborts(input)
    })
    const closableServer = createClosableServer()
    mocks.createServer.mockReturnValue(closableServer.server as any)

    const bluebubbles = await import("../../../senses/bluebubbles")
    const server = bluebubbles.startBlueBubblesApp()
    const handler = mocks.createServer.mock.calls[0]?.[0] as (req: unknown, res: unknown) => Promise<void>
    const response = createMockResponse()
    void handler(createMockRequest("POST", "/bluebubbles-webhook?password=secret-token", dmTopLevelPayload), response.res)
    await waitFor(() => mocks.sendText.mock.calls.length === 1)

    await bluebubbles.stopBlueBubblesApp(server)
    expect(mocks.listPendingSemanticCaptures("testagent")).toHaveLength(0)
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_turn_abandoned",
      meta: expect.objectContaining({ reason: "shutdown", spokeBeforeEnd: true }),
    }))
  })

  it("records a turn whose mid-turn message was still sending when the deadline fired, so recovery does not repeat it", async () => {
    vi.useFakeTimers()
    const tempAgentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(tempAgentRoot)
    const speakLands = createDeferred<{ messageGuid: string }>()
    mocks.sendText.mockImplementationOnce(() => speakLands.promise)
    mocks.handleInboundTurn.mockImplementationOnce(async (input: any) => {
      input.callbacks.onModelStart()
      input.callbacks.onTextChunk("checking on that now")
      await input.callbacks.flushNow()
      return rejectWhenTurnAborts(input)
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const handling = bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)
    for (let attempt = 0; attempt < 20 && mocks.sendText.mock.calls.length === 0; attempt++) {
      await vi.advanceTimersByTimeAsync(0)
      await flushAsyncWork()
    }
    expect(mocks.sendText).toHaveBeenCalledTimes(1)

    // The deadline fires while the message is on its way; it lands afterwards.
    await vi.advanceTimersByTimeAsync(600_000)
    speakLands.resolve({ messageGuid: "speak-guid" })
    await expect(handling).resolves.toEqual(expect.objectContaining({
      reason: "turn_timeout",
      spokeBeforeEnd: true,
    }))
    expect(mocks.listPendingSemanticCaptures("testagent")).toHaveLength(0)
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_turn_abandoned",
      meta: expect.objectContaining({ reason: "turn_timeout", spokeBeforeEnd: true }),
    }))
  })

  it("records a turn whose mid-turn message was still sending when shutdown stopped it", async () => {
    const tempAgentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(tempAgentRoot)
    mocks.listRecentMessages.mockResolvedValue([])
    const speakLands = createDeferred<{ messageGuid: string }>()
    mocks.sendText.mockImplementationOnce(() => speakLands.promise)
    mocks.handleInboundTurn.mockImplementationOnce(async (input: any) => {
      input.callbacks.onModelStart()
      input.callbacks.onTextChunk("checking on that now")
      await input.callbacks.flushNow()
      return rejectWhenTurnAborts(input)
    })
    const closableServer = createClosableServer()
    mocks.createServer.mockReturnValue(closableServer.server as any)

    const bluebubbles = await import("../../../senses/bluebubbles")
    const server = bluebubbles.startBlueBubblesApp()
    const handler = mocks.createServer.mock.calls[0]?.[0] as (req: unknown, res: unknown) => Promise<void>
    void handler(createMockRequest("POST", "/bluebubbles-webhook?password=secret-token", dmTopLevelPayload), createMockResponse().res)
    await waitFor(() => mocks.sendText.mock.calls.length === 1)

    const stopping = bluebubbles.stopBlueBubblesApp(server)
    speakLands.resolve({ messageGuid: "speak-guid" })
    await stopping
    expect(mocks.listPendingSemanticCaptures("testagent")).toHaveLength(0)
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_turn_abandoned",
      meta: expect.objectContaining({ reason: "shutdown", spokeBeforeEnd: true }),
    }))
  })

  it("records a spoken turn stopped by shutdown before waiting for the turn's cleanup", async () => {
    const tempAgentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(tempAgentRoot)
    mocks.listRecentMessages.mockResolvedValue([])
    const releaseTurn = createDeferred<never>()
    mocks.handleInboundTurn.mockImplementationOnce(async (input: any) => {
      input.callbacks.onModelStart()
      input.callbacks.onTextChunk("checking on that now")
      await input.callbacks.flushNow()
      // A provider that ignores the abort keeps the turn running for a while.
      return releaseTurn.promise
    })
    const closableServer = createClosableServer()
    mocks.createServer.mockReturnValue(closableServer.server as any)

    const bluebubbles = await import("../../../senses/bluebubbles")
    const server = bluebubbles.startBlueBubblesApp()
    const handler = mocks.createServer.mock.calls[0]?.[0] as (req: unknown, res: unknown) => Promise<void>
    void handler(createMockRequest("POST", "/bluebubbles-webhook?password=secret-token", dmTopLevelPayload), createMockResponse().res)
    await waitFor(() => mocks.sendText.mock.calls.length === 1)

    const stopping = bluebubbles.stopBlueBubblesApp(server)
    await new Promise((resolve) => setTimeout(resolve, 20))
    // The process may exit here, before the turn's cleanup finishes.
    expect(mocks.listPendingSemanticCaptures("testagent")).toHaveLength(0)

    releaseTurn.reject(new Error("provider stopped"))
    await stopping
    expect(mocks.listPendingSemanticCaptures("testagent")).toHaveLength(0)
  })

  it("stops paginating catch-up once a full page reaches the catch-up cutoff", async () => {
    const now = Date.now()
    mocks.listRecentMessages.mockResolvedValueOnce(Array.from({ length: 50 }, (_, index) => makeCatchUpMessage({
      messageGuid: `old-page-${index}`,
      timestamp: now - 120_000 - index,
    })))

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.catchUpMissedBlueBubblesMessages({}, {
      upstreamStatus: "ok",
      detail: "upstream reachable",
      lastCheckedAt: new Date(now).toISOString(),
      pendingRecoveryCount: 0,
    })

    expect(mocks.listRecentMessages).toHaveBeenCalledTimes(1)
    expect(result).toEqual(expect.objectContaining({
      inspected: 50,
      recovered: 0,
      skipped: 50,
      failed: 0,
    }))
    expect(mocks.repairEvent).not.toHaveBeenCalled()
  })

  it("marks catch-up unhealthy when the bounded page limit is reached before the cutoff", async () => {
    const now = Date.now()
    mocks.listRecentMessages.mockImplementation(async ({ offset = 0 } = {}) => Array.from({ length: 50 }, (_, index) =>
      makeCatchUpMessage({
        messageGuid: `limit-page-${offset}-${index}`,
        timestamp: now - index,
        fromMe: true,
      })))

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.catchUpMissedBlueBubblesMessages({}, {
      upstreamStatus: "ok",
      detail: "upstream reachable",
      lastCheckedAt: new Date(now).toISOString(),
      pendingRecoveryCount: 0,
    })

    expect(mocks.listRecentMessages).toHaveBeenCalledTimes(20)
    expect(result).toEqual(expect.objectContaining({
      inspected: 1000,
      recovered: 0,
      skipped: 1000,
      failed: 1,
    }))
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      level: "warn",
      event: "senses.bluebubbles_catchup_error",
      meta: expect.objectContaining({
        inspectedPages: 20,
        reason: "catch-up page limit reached before the outage window cutoff",
      }),
    }))
  })

  it("skips catch-up messages that are outgoing, too old, or already semantically handled", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    const now = Date.now()

    const alreadyHandled = await queueStoredSemanticCaptureFromEvent(makeCatchUpMessage({
      messageGuid: "already-recorded-guid",
      timestamp: now - 1_000,
    }))
    mocks.semanticHandled.set(alreadyHandled.keyHash, {
      schemaVersion: 1,
      canonicalKey: alreadyHandled.canonicalKey,
      keyHash: alreadyHandled.keyHash,
      handledAt: new Date(now).toISOString(),
      outcome: "message_completed",
      detailCode: null,
    })

    mocks.listRecentMessages.mockResolvedValueOnce([
      makeCatchUpMessage({ messageGuid: "from-me-guid", timestamp: now - 1_000, fromMe: true }),
      makeCatchUpMessage({ messageGuid: "too-old-guid", timestamp: now - 120_000 }),
      makeCatchUpMessage({ messageGuid: "already-recorded-guid", timestamp: now - 1_000 }),
    ])

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.catchUpMissedBlueBubblesMessages({}, {
      upstreamStatus: "ok",
      detail: "upstream reachable",
      lastCheckedAt: new Date(now).toISOString(),
      pendingRecoveryCount: 0,
    })

    expect(result).toEqual(expect.objectContaining({
      inspected: 3,
      recovered: 0,
      skipped: 3,
      failed: 0,
    }))
    expect(mocks.repairEvent).not.toHaveBeenCalled()
  })

  it("keeps catch-up messages with unobserved direction audit-only before recovery", async () => {
    const tempAgentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(tempAgentRoot)
    const now = Date.now()
    mocks.listRecentMessages.mockResolvedValueOnce([
      makeCatchUpMessage({
        messageGuid: "catchup-unknown-direction",
        timestamp: now - 1_000,
        fromMe: null,
      }),
    ])

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.catchUpMissedBlueBubblesMessages({}, {
      upstreamStatus: "error",
      detail: "down",
      pendingRecoveryCount: 0,
    })

    expect(result).toEqual(expect.objectContaining({
      inspected: 1,
      recovered: 0,
      skipped: 1,
      failed: 0,
    }))
    expect(mocks.writeSemanticCapture).not.toHaveBeenCalled()
    expect(mocks.acquireSemanticClaim).not.toHaveBeenCalled()
    expect(mocks.repairEvent).not.toHaveBeenCalled()
    expect(mocks.runAgent).not.toHaveBeenCalled()
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_direction_unobserved",
      meta: expect.objectContaining({
        messageGuid: "catchup-unknown-direction",
        source: "upstream-catchup",
      }),
    }))
  })

  it("does not let a captured-but-unhandled semantic record suppress catch-up recovery", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    const now = Date.now()

    await queueStoredSemanticCaptureFromEvent(makeCatchUpMessage({
      messageGuid: "captured-only-guid",
      timestamp: now - 1_000,
      textForAgent: "this was captured but never handled",
    }))

    mocks.listRecentMessages.mockResolvedValueOnce([
      makeCatchUpMessage({
        messageGuid: "captured-only-guid",
        timestamp: now - 1_000,
        textForAgent: "this was captured but never handled",
      }),
    ])

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.catchUpMissedBlueBubblesMessages({}, {
      upstreamStatus: "ok",
      detail: "upstream reachable",
      lastCheckedAt: new Date(now).toISOString(),
      pendingRecoveryCount: 0,
    })

    expect(result).toEqual(expect.objectContaining({
      inspected: 1,
      recovered: 1,
      skipped: 0,
      failed: 0,
      lastRecoveredMessageGuid: "captured-only-guid",
    }))
    expect(mocks.runAgent).toHaveBeenCalledTimes(1)
  })

  it("does not double-queue semantic captures when runtime sync is only discovering work", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    const now = Date.now()

    await queueStoredSemanticCaptureFromEvent(makeCatchUpMessage({
      messageGuid: "captured-runtime-queued-guid",
      timestamp: now - 1_000,
      textForAgent: "already queued for recovery",
    }))

    mocks.listRecentMessages.mockResolvedValueOnce([
      makeCatchUpMessage({
        messageGuid: "captured-runtime-queued-guid",
        timestamp: now - 1_000,
        textForAgent: "already queued for recovery",
      }),
    ])

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.catchUpMissedBlueBubblesMessages({}, {
      upstreamStatus: "ok",
      detail: "upstream reachable",
      lastCheckedAt: new Date(now).toISOString(),
      pendingRecoveryCount: 1,
    }, { processTurns: false })

    expect(result).toEqual(expect.objectContaining({
      inspected: 1,
      recovered: 0,
      skipped: 1,
      failed: 0,
    }))
    expect(result.queued).toBeUndefined()
    expect(mocks.repairEvent).not.toHaveBeenCalled()
    expect(mocks.runAgent).not.toHaveBeenCalled()
  })

  it("revokes an older live turn when runtime sync queues a new same-chat capture", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    const now = Date.now()
    const candidate = makeCatchUpMessage({
      messageGuid: "runtime-sync-revocation-guid",
      timestamp: now - 1_000,
      textForAgent: "queue this without letting the older reply escape",
    })
    mocks.listRecentMessages.mockResolvedValueOnce([candidate])

    const bluebubbles = await import("../../../senses/bluebubbles")
    const latestTurns = await import("../../../senses/bluebubbles/latest-turn")
    const activeReservation = latestTurns.reserveObservation({
      chatGuid: candidate.chat.chatGuid,
      chatIdentifier: candidate.chat.chatIdentifier,
    })
    const activePromotion = latestTurns.promote(activeReservation, {
      chatGuid: candidate.chat.chatGuid,
      chatIdentifier: candidate.chat.chatIdentifier,
    })
    if (activePromotion.status !== "promoted") throw new Error("expected active promotion")

    const result = await bluebubbles.catchUpMissedBlueBubblesMessages({}, {
      upstreamStatus: "ok",
      detail: "upstream reachable",
      lastCheckedAt: new Date(now).toISOString(),
      pendingRecoveryCount: 0,
    }, { processTurns: false })

    expect(result).toEqual({
      inspected: 1,
      recovered: 0,
      skipped: 0,
      queued: 1,
      failed: 0,
    })
    expect(activePromotion.capability.signal.aborted).toBe(true)
    expect(mocks.runAgent).not.toHaveBeenCalled()
    expect(mocks.sendText).not.toHaveBeenCalled()
  })

  it("keeps catch-up candidates skipped when repair cannot produce an inbound message", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    const candidate = makeCatchUpMessage({ messageGuid: "catchup-still-mutation" })
    mocks.listRecentMessages.mockResolvedValueOnce([candidate])
    mocks.repairEvent.mockResolvedValueOnce({
      kind: "mutation",
      eventType: "updated-message",
      mutationType: "delivery",
      messageGuid: "catchup-still-mutation",
      timestamp: candidate.timestamp,
      fromMe: false,
      sender: candidate.sender,
      chat: candidate.chat,
      shouldNotifyAgent: false,
      textForAgent: "message marked as delivered",
      requiresRepair: false,
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.catchUpMissedBlueBubblesMessages({}, {
      upstreamStatus: "error",
      detail: "down",
      pendingRecoveryCount: 0,
    })

    expect(result).toEqual(expect.objectContaining({ inspected: 1, recovered: 0, skipped: 1, failed: 0 }))
    expect(mocks.runAgent).not.toHaveBeenCalled()
  })

  it("bootstraps catch-up messages into the inbound sidecar when the session already answered the text", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    mocks.loadSession.mockReturnValue({
      messages: [
        { role: "system", content: "system prompt" },
        { role: "user", content: "already handled upstream catchup" },
        { role: "assistant", content: "answered before the restart" },
      ],
    })
    mocks.listRecentMessages.mockResolvedValueOnce([
      makeCatchUpMessage({
        messageGuid: "catchup-already-in-session",
        textForAgent: "already handled upstream catchup",
      }),
    ])

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.catchUpMissedBlueBubblesMessages({}, {
      upstreamStatus: "error",
      detail: "down",
      pendingRecoveryCount: 0,
    })

    expect(result).toEqual(expect.objectContaining({ inspected: 1, recovered: 0, skipped: 1, failed: 0 }))
    expect(mocks.runAgent).not.toHaveBeenCalled()

    const { hasRecordedBlueBubblesInbound } = await import("../../../senses/bluebubbles/inbound-log")
    expect(hasRecordedBlueBubblesInbound("testagent", "chat:any;-;owner@example.test", "catchup-already-in-session")).toBe(true)
  })

  it("records catch-up query failures without crashing the recovery pass", async () => {
    mocks.listRecentMessages.mockRejectedValueOnce(new Error("query exploded"))

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.catchUpMissedBlueBubblesMessages({}, {
      upstreamStatus: "error",
      detail: "down",
      pendingRecoveryCount: 0,
    })

    expect(result).toEqual(expect.objectContaining({ inspected: 0, recovered: 0, skipped: 0, failed: 1 }))
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      level: "warn",
      event: "senses.bluebubbles_catchup_error",
      meta: expect.objectContaining({ reason: "query exploded" }),
    }))
  })

  it("propagates runtime shutdown when it lands inside a catch-up query", async () => {
    const controller = new AbortController()
    const shutdown = new Error("catch-up query shutdown")
    mocks.listRecentMessages.mockImplementationOnce(async () => {
      controller.abort(shutdown)
      throw shutdown
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    await expect(bluebubbles.catchUpMissedBlueBubblesMessages({}, undefined, {
      lifecycleSignal: controller.signal,
    })).rejects.toBe(shutdown)
    expect(mocks.emitNervesEvent).not.toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_catchup_error",
    }))
  })

  it("skips catch-up cleanly for older injected clients without recent-message query support", async () => {
    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.catchUpMissedBlueBubblesMessages({
      createClient: () => ({
        checkHealth: vi.fn(),
        editMessage: vi.fn(),
        getMessageText: vi.fn(),
        markChatRead: vi.fn(),
        repairEvent: vi.fn(),
        sendText: vi.fn(),
        setTyping: vi.fn(),
      } as any),
    })

    expect(result).toEqual({ inspected: 0, recovered: 0, skipped: 0, failed: 0 })
  })

  it("falls back to the first catch-up window when previous runtime timestamp is invalid", async () => {
    mocks.listRecentMessages.mockResolvedValueOnce([])

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.catchUpMissedBlueBubblesMessages({}, {
      upstreamStatus: "ok",
      detail: "upstream reachable",
      lastCheckedAt: "not-a-date",
      pendingRecoveryCount: 0,
    })

    expect(result).toEqual({ inspected: 0, recovered: 0, skipped: 0, failed: 0 })
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_catchup_start",
      meta: expect.objectContaining({
        pageSize: 50,
        maxPages: 20,
      }),
    }))
  })

  it("carries a late arrival into the next pass when its turn failed, then lets it go once a pass is clean", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    const now = Date.now()
    const sentAt = now - 10 * 60_000
    fakeArrivalDatabase([{ rowId: 101, sentAt, fromMe: false }])
    mocks.listRecentMessages.mockResolvedValue([makeCatchUpMessage({ messageGuid: "late-failed-guid", timestamp: sentAt })])
    mocks.runAgent.mockRejectedValueOnce(new Error("turn exploded"))
    const state = { upstreamStatus: "ok" as const, detail: "upstream reachable", catchUpThrough: new Date(now).toISOString(), catchUpRowId: 100, pendingRecoveryCount: 0 }

    const bluebubbles = await import("../../../senses/bluebubbles")
    const first = await bluebubbles.catchUpMissedBlueBubblesMessages({}, state)
    expect(first).toEqual(expect.objectContaining({ failed: 1, arrivalCursor: 101, lateSince: new Date(sentAt).toISOString() }))

    // The cursor has moved past it, so only the carried sent time brings the next pass back to it.
    mocks.emitNervesEvent.mockClear()
    const second = await bluebubbles.catchUpMissedBlueBubblesMessages({}, { ...state, catchUpRowId: 101, catchUpLateSince: first.lateSince! })
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_catchup_start",
      meta: expect.objectContaining({ since: new Date(sentAt).toISOString() }),
    }))
    expect(second).toEqual(expect.objectContaining({ failed: 0, recovered: 1 }))
    expect(second.lateSince).toBeUndefined()
  })

  it("carries nothing for a late arrival the sent-time scan cannot reach, and drops a carried time older than a day", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    const now = Date.now()
    const sentAt = now - 20 * 60 * 60_000
    fakeArrivalDatabase([{ rowId: 101, sentAt, fromMe: false }])
    mocks.listRecentMessages.mockImplementation(async ({ offset = 0 } = {}) => Array.from({ length: 50 }, (_, index) =>
      makeCatchUpMessage({ messageGuid: `busy-${offset}-${index}`, timestamp: now - offset - index, fromMe: true })))
    const state = { upstreamStatus: "ok" as const, detail: "upstream reachable", catchUpThrough: new Date(now).toISOString(), catchUpRowId: 100, pendingRecoveryCount: 0 }

    const bluebubbles = await import("../../../senses/bluebubbles")
    // The next pass would hit the same page limit before reaching it, so carrying it would only fail every pass for a day.
    const limited = await bluebubbles.catchUpMissedBlueBubblesMessages({}, state)
    expect(limited).toEqual(expect.objectContaining({ failed: 1, arrivalCursor: 101 }))
    expect(limited.lateSince).toBeUndefined()

    // A carried time older than the day-long lookback is dropped, so it cannot pin every pass.
    mocks.listRecentMessages.mockResolvedValue([])
    mocks.emitNervesEvent.mockClear()
    const expired = await bluebubbles.catchUpMissedBlueBubblesMessages({}, {
      ...state,
      catchUpRowId: 101,
      catchUpLateSince: new Date(now - 25 * 60 * 60_000).toISOString(),
    })
    expect(expired).toEqual(expect.objectContaining({ failed: 0 }))
    expect(expired.lateSince).toBeUndefined()
    const start = mocks.emitNervesEvent.mock.calls.map(([event]) => event).find((event) => event.event === "senses.bluebubbles_catchup_start")!
    expect(Date.parse(start.meta.since)).toBeGreaterThan(now - 5 * 60_000)
  })

  it("keeps the cursor on a late arrival when more than a page of messages was sent after it", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    const now = Date.now()
    // Row 200 landed last but was sent two hours ago, so the newest page by sent time holds only rows below it.
    fakeArrivalDatabase([
      ...Array.from({ length: 150 }, (_, index) => ({ rowId: 50 + index, sentAt: now - 60 * 60_000 + index, fromMe: true })),
      { rowId: 200, sentAt: now - 2 * 60 * 60_000, fromMe: false },
    ])
    const state = { upstreamStatus: "ok" as const, detail: "upstream reachable", catchUpThrough: new Date(now).toISOString(), catchUpRowId: 200, pendingRecoveryCount: 0 }

    const bluebubbles = await import("../../../senses/bluebubbles")
    await expect(bluebubbles.catchUpMissedBlueBubblesMessages({}, state)).resolves.toEqual(expect.objectContaining({ arrivalCursor: 200 }))
    expect(mocks.emitNervesEvent).not.toHaveBeenCalledWith(expect.objectContaining({ event: "senses.bluebubbles_arrival_cursor_reset" }))
  })

  it("keeps partial catch-up pages when a later query fails", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    const now = Date.now()
    mocks.listRecentMessages
      .mockResolvedValueOnce(Array.from({ length: 50 }, (_, index) => makeCatchUpMessage({
        messageGuid: `partial-query-${index}`,
        timestamp: now - index,
        fromMe: true,
      })))
      .mockRejectedValueOnce("query string exploded")

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.catchUpMissedBlueBubblesMessages()

    expect(result).toEqual(expect.objectContaining({ inspected: 50, recovered: 0, skipped: 50, failed: 1 }))
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      level: "warn",
      event: "senses.bluebubbles_catchup_error",
      meta: expect.objectContaining({
        offset: 50,
        reason: "query string exploded",
      }),
    }))
  })

  it("records per-message catch-up failures and continues the pass", async () => {
    const candidate = makeCatchUpMessage({ messageGuid: "catchup-message-fails" })
    mocks.listRecentMessages.mockResolvedValueOnce([candidate])
    mocks.repairEvent.mockRejectedValueOnce("repair string exploded")

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.catchUpMissedBlueBubblesMessages({}, {
      upstreamStatus: "error",
      detail: "down",
      pendingRecoveryCount: 0,
    })

    expect(result).toEqual(expect.objectContaining({ inspected: 1, recovered: 0, skipped: 0, failed: 1 }))
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      level: "warn",
      event: "senses.bluebubbles_catchup_error",
      meta: expect.objectContaining({
        messageGuid: "catchup-message-fails",
        reason: "repair string exploded",
      }),
    }))
  })

  it("records Error per-message catch-up failures with the Error message", async () => {
    const candidate = makeCatchUpMessage({ messageGuid: "catchup-message-error-fails" })
    mocks.listRecentMessages.mockResolvedValueOnce([candidate])
    mocks.repairEvent.mockRejectedValueOnce(new Error("repair error exploded"))

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.catchUpMissedBlueBubblesMessages({}, {
      upstreamStatus: "error",
      detail: "down",
      pendingRecoveryCount: 0,
    })

    expect(result).toEqual(expect.objectContaining({ inspected: 1, recovered: 0, skipped: 0, failed: 1 }))
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      level: "warn",
      event: "senses.bluebubbles_catchup_error",
      meta: expect.objectContaining({
        messageGuid: "catchup-message-error-fails",
        reason: "repair error exploded",
      }),
    }))
  })

  it("propagates runtime shutdown from an active catch-up candidate", async () => {
    const controller = new AbortController()
    const shutdown = new Error("catch-up candidate shutdown")
    const candidate = makeCatchUpMessage({ messageGuid: "catchup-shutdown-active" })
    mocks.listRecentMessages.mockResolvedValueOnce([candidate])
    mocks.repairEvent.mockImplementationOnce(async () => {
      controller.abort(shutdown)
      throw shutdown
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    await expect(bluebubbles.catchUpMissedBlueBubblesMessages({}, undefined, {
      lifecycleSignal: controller.signal,
    })).rejects.toBe(shutdown)
    expect(mocks.emitNervesEvent).not.toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_catchup_error",
      meta: expect.objectContaining({ messageGuid: "catchup-shutdown-active" }),
    }))
  })

  it("keeps a timed-out upstream catch-up turn pending for replay after repair succeeds", async () => {
    vi.useFakeTimers()
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    const candidate = makeCatchUpMessage({
      messageGuid: "catchup-timeout-guid",
      timestamp: Date.now() - 1_000,
      textForAgent: "catch-up timeout should stay pending",
    })
    mocks.listRecentMessages.mockResolvedValueOnce([candidate])
    mocks.repairEvent.mockResolvedValueOnce(candidate)
    const lateTurn = createDeferred<any>()
    mocks.handleInboundTurn.mockImplementationOnce(() => lateTurn.promise)

    const bluebubbles = await import("../../../senses/bluebubbles")
    const recovery = bluebubbles.catchUpMissedBlueBubblesMessages({}, {
      upstreamStatus: "error",
      detail: "down",
      pendingRecoveryCount: 0,
    })
    for (let attempt = 0; attempt < 10 && mocks.handleInboundTurn.mock.calls.length === 0; attempt++) {
      await vi.advanceTimersByTimeAsync(0)
      await flushAsyncWork()
    }

    await vi.advanceTimersByTimeAsync(600_000)
    lateTurn.reject("late catch-up turn exploded")
    await flushAsyncWork()
    const result = await recovery

    expect(result).toEqual(expect.objectContaining({ inspected: 1, recovered: 0, skipped: 1, failed: 0 }))
    const { getBlueBubblesProcessedLogPath, hasProcessedBlueBubblesMessage } = await import("../../../senses/bluebubbles/processed-log")
    expect(hasProcessedBlueBubblesMessage("testagent", "chat:any;-;owner@example.test", "catchup-timeout-guid")).toBe(false)
    const processedLogPath = getBlueBubblesProcessedLogPath("testagent", "chat:any;-;owner@example.test")
    const processedLog = fs.existsSync(processedLogPath) ? fs.readFileSync(processedLogPath, "utf-8") : ""
    expect(processedLog).not.toContain("\"messageGuid\":\"catchup-timeout-guid\"")
    expect(mocks.writeSemanticHandled).not.toHaveBeenCalled()
    expect(mocks.listPendingSemanticCaptures("testagent")).toHaveLength(1)
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_recovery_error",
      meta: expect.objectContaining({
        messageGuid: "catchup-timeout-guid",
        source: "upstream-catchup",
        reason: "late catch-up turn exploded",
      }),
    }))
  })

  it("keeps identifier-only pre-v1 backlog candidates audit-only instead of inventing routing or sender metadata", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)

    const { getBlueBubblesMutationLogPath } = await import("../../../senses/bluebubbles/mutation-log")
    const mutationLogPath = getBlueBubblesMutationLogPath("testagent", "chat_identifier:missing-target")
    fs.mkdirSync(path.dirname(mutationLogPath), { recursive: true })
    fs.writeFileSync(
      mutationLogPath,
      JSON.stringify({
        recordedAt: "not-a-date",
        eventType: "updated-message",
        mutationType: "delivery",
        messageGuid: "fallback-routing-guid",
        targetMessageGuid: null,
        chatGuid: null,
        chatIdentifier: null,
        sessionKey: "chat_identifier:missing-target",
        shouldNotifyAgent: false,
        textForAgent: "message marked as delivered",
        fromMe: false,
      }) + "\n",
      "utf-8",
    )

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.recoverMissedBlueBubblesMessages()

    expect(result).toEqual(expect.objectContaining({ recovered: 0, skipped: 1, pending: 0, failed: 0 }))
    expect(mocks.repairEvent).not.toHaveBeenCalled()
    expect(mocks.acquireSemanticClaim).not.toHaveBeenCalled()
    expect(mocks.writeSemanticHandled).not.toHaveBeenCalled()
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_legacy_recovery_blocked",
      meta: expect.objectContaining({ actorPresent: false }),
    }))
  })

  it("still recovers v1 semantic messages when the repaired agent text is empty and the session cannot dedupe by content", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)

    await queueStoredSemanticCapture({
      ...dmTopLevelPayload,
      data: {
        ...dmTopLevelPayload.data,
        guid: "empty-fragment-guid",
        text: "",
        dateCreated: Date.parse("2026-03-11T18:17:29.000Z"),
      },
    })
    mocks.repairEvent.mockResolvedValueOnce({
      kind: "message",
      eventType: "new-message",
      messageGuid: "empty-fragment-guid",
      timestamp: Date.parse("2026-03-11T18:17:29.000Z"),
      fromMe: false,
      sender: {
        provider: "imessage-handle",
        externalId: "owner@example.test",
        rawId: "owner@example.test",
        displayName: "owner@example.test",
      },
      chat: {
        chatGuid: "any;-;owner@example.test",
        chatIdentifier: "owner@example.test",
        isGroup: false,
        sessionKey: "chat:any;-;owner@example.test",
        sendTarget: { kind: "chat_guid", value: "any;-;owner@example.test" },
        participantHandles: [],
      },
      text: "",
      textForAgent: "",
      attachments: [],
      hasPayloadData: false,
      requiresRepair: false,
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.recoverCapturedBlueBubblesInboundMessages()

    expect(result).toEqual(expect.objectContaining({ recovered: 1, skipped: 0, failed: 0 }))
    expect(mocks.runAgent).toHaveBeenCalledTimes(1)
  })

  it("syncs BlueBubbles runtime state immediately, repeats on the interval, and stops after server close", async () => {
    vi.useFakeTimers()
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)

    const closableServer = createClosableServer()
    mocks.createServer.mockReturnValue(closableServer.server as any)

    const bluebubbles = await import("../../../senses/bluebubbles")
    bluebubbles.startBlueBubblesApp()
    await flushAsyncWork()

    const runtimePath = path.join(tempAgentRoot, "state", "senses", "bluebubbles", "runtime.json")
    expect(mocks.checkHealth).toHaveBeenCalledTimes(1)
    await vi.advanceTimersByTimeAsync(1)
    await flushAsyncWork()
    expect(fs.existsSync(runtimePath)).toBe(true)
    expect(JSON.parse(fs.readFileSync(runtimePath, "utf-8"))).toEqual(
      expect.objectContaining({
        upstreamStatus: "ok",
        detail: "upstream reachable",
        pendingRecoveryCount: 0,
      }),
    )

    await vi.advanceTimersByTimeAsync(30_000)
    expect(mocks.checkHealth).toHaveBeenCalledTimes(2)

    closableServer.close()
    await vi.advanceTimersByTimeAsync(30_000)
    expect(mocks.checkHealth).toHaveBeenCalledTimes(2)
  })

  it("keeps runtime sync single-flight when the periodic interval fires during startup sync", async () => {
    vi.useFakeTimers()
    const startupHealth = createDeferred<void>()
    mocks.checkHealth.mockReturnValueOnce(startupHealth.promise)
    const closableServer = createClosableServer()
    mocks.createServer.mockReturnValue(closableServer.server as any)

    const bluebubbles = await import("../../../senses/bluebubbles")
    bluebubbles.startBlueBubblesApp()
    expect(mocks.checkHealth).toHaveBeenCalledTimes(1)

    await vi.advanceTimersByTimeAsync(30_000)
    expect(mocks.checkHealth).toHaveBeenCalledTimes(1)

    startupHealth.resolve()
    await flushAsyncWork()
    await vi.advanceTimersByTimeAsync(30_000)
    expect(mocks.checkHealth).toHaveBeenCalledTimes(2)
    closableServer.close()
  })

  it("logs a failed runtime sync at warn, retries it with backoff, and logs the recovery", async () => {
    vi.useFakeTimers()
    const tempAgentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(tempAgentRoot)
    mocks.listRecentMessages.mockResolvedValue([])
    mocks.checkHealth
      .mockRejectedValueOnce(new Error("Cannot reach BlueBubbles"))
      .mockRejectedValueOnce(new Error("Cannot reach BlueBubbles"))
      .mockResolvedValue(undefined)
    const closableServer = createClosableServer()
    mocks.createServer.mockReturnValue(closableServer.server as any)
    const { readBlueBubblesRuntimeState } = await import("../../../senses/bluebubbles/runtime-state")

    const bluebubbles = await import("../../../senses/bluebubbles")
    bluebubbles.startBlueBubblesApp()
    await flushAsyncWork()
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      level: "warn",
      event: "senses.bluebubbles_runtime_sync_failed",
      meta: expect.objectContaining({ reason: "Cannot reach BlueBubbles", probePassed: false }),
    }))
    expect(readBlueBubblesRuntimeState("testagent").upstreamStatus).toBe("error")

    // Retries come sooner than the 30 s interval: 5 s, then 10 s.
    await vi.advanceTimersByTimeAsync(4_999)
    expect(mocks.checkHealth).toHaveBeenCalledTimes(1)
    await vi.advanceTimersByTimeAsync(1)
    expect(mocks.checkHealth).toHaveBeenCalledTimes(2)
    await vi.advanceTimersByTimeAsync(9_999)
    expect(mocks.checkHealth).toHaveBeenCalledTimes(2)
    await vi.advanceTimersByTimeAsync(1)
    expect(mocks.checkHealth).toHaveBeenCalledTimes(3)
    await flushAsyncWork()

    expect(readBlueBubblesRuntimeState("testagent").upstreamStatus).toBe("ok")
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      level: "warn",
      event: "senses.bluebubbles_upstream_recovered",
      meta: expect.objectContaining({ previousDetail: "Cannot reach BlueBubbles" }),
    }))
    // Once it has recovered, syncs go back to the 30 s interval, which next fires at 30 s.
    await vi.advanceTimersByTimeAsync(14_999)
    expect(mocks.checkHealth).toHaveBeenCalledTimes(3)
    await vi.advanceTimersByTimeAsync(1)
    expect(mocks.checkHealth).toHaveBeenCalledTimes(4)
    closableServer.close()
  })

  it("stops retrying early once backoff reaches the 30 s interval, and lets the interval retry", async () => {
    vi.useFakeTimers()
    const tempAgentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(tempAgentRoot)
    mocks.checkHealth.mockRejectedValue(new Error("Cannot reach BlueBubbles"))
    const closableServer = createClosableServer()
    mocks.createServer.mockReturnValue(closableServer.server as any)

    const bluebubbles = await import("../../../senses/bluebubbles")
    bluebubbles.startBlueBubblesApp()
    await flushAsyncWork()
    // Failures at 0 s, 5 s and 15 s; the interval at 30 s replaces the retry due at 35 s.
    await vi.advanceTimersByTimeAsync(15_000)
    expect(mocks.checkHealth).toHaveBeenCalledTimes(3)
    await vi.advanceTimersByTimeAsync(15_000)
    expect(mocks.checkHealth).toHaveBeenCalledTimes(4)
    await vi.advanceTimersByTimeAsync(29_999)
    expect(mocks.checkHealth).toHaveBeenCalledTimes(4)
    await vi.advanceTimersByTimeAsync(1)
    expect(mocks.checkHealth).toHaveBeenCalledTimes(5)
    // The probe logs each failure itself; the sync adds one line when the streak starts, not one per retry.
    expect(mocks.emitNervesEvent.mock.calls.filter(([event]) => event.event === "senses.bluebubbles_runtime_sync_failed")).toHaveLength(1)
    closableServer.close()
    expect(vi.getTimerCount()).toBe(0)
  })

  it("logs a runtime sync that fails after its probe passed, which used to be silent", async () => {
    vi.useFakeTimers()
    const tempAgentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(tempAgentRoot)
    const createClient = vi.fn()
      .mockReturnValueOnce({})
      .mockReturnValueOnce({ checkHealth: mocks.checkHealth, listRecentMessages: mocks.listRecentMessages })
      .mockImplementationOnce(() => { throw new Error("catch-up client failed") })
      .mockReturnValue({ checkHealth: mocks.checkHealth, listRecentMessages: mocks.listRecentMessages })
    const closableServer = createClosableServer()
    mocks.createServer.mockReturnValue(closableServer.server as any)

    const bluebubbles = await import("../../../senses/bluebubbles")
    bluebubbles.startBlueBubblesApp({ createClient } as any)
    await flushAsyncWork()

    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      level: "warn",
      event: "senses.bluebubbles_runtime_sync_failed",
      meta: expect.objectContaining({ reason: "catch-up client failed", probePassed: true }),
    }))
    closableServer.close()
  })

  it("abandons a runtime sync that never finishes, so later syncs still prove the listener is alive", async () => {
    vi.useFakeTimers()
    const tempAgentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(tempAgentRoot)
    mocks.listRecentMessages.mockResolvedValue([])
    const stuckHealth = createDeferred<void>()
    mocks.checkHealth.mockReturnValueOnce(stuckHealth.promise).mockResolvedValue(undefined)
    const closableServer = createClosableServer()
    mocks.createServer.mockReturnValue(closableServer.server as any)
    const { readBlueBubblesRuntimeState, writeBlueBubblesRuntimeState } = await import("../../../senses/bluebubbles/runtime-state")
    const earlierProof = new Date(Date.now() - 60_000).toISOString()
    writeBlueBubblesRuntimeState("testagent", { upstreamStatus: "ok", detail: "upstream reachable", lastCheckedAt: earlierProof, pendingRecoveryCount: 0 })

    const bluebubbles = await import("../../../senses/bluebubbles")
    bluebubbles.startBlueBubblesApp()
    await flushAsyncWork()

    // Under two minutes without progress, a slow sync keeps its slot, and each tick it skips still says the listener is alive.
    await vi.advanceTimersByTimeAsync(30_000)
    expect(readBlueBubblesRuntimeState("testagent")).toEqual(expect.objectContaining({ lastCheckedAt: earlierProof, lastHeartbeatAt: new Date(Date.now()).toISOString() }))
    await vi.advanceTimersByTimeAsync(60_000)
    expect(mocks.checkHealth).toHaveBeenCalledTimes(1)
    expect(mocks.emitNervesEvent).not.toHaveBeenCalledWith(expect.objectContaining({ event: "senses.bluebubbles_runtime_sync_timeout" }))

    await vi.advanceTimersByTimeAsync(30_000)
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      level: "warn",
      event: "senses.bluebubbles_runtime_sync_timeout",
      meta: expect.objectContaining({ runningMs: 120_000, idleMs: 120_000 }),
    }))
    expect(mocks.checkHealth).toHaveBeenCalledTimes(2)
    await flushAsyncWork()
    const provedAt = new Date(Date.now()).toISOString()
    expect(readBlueBubblesRuntimeState("testagent")).toEqual(expect.objectContaining({ upstreamStatus: "ok", lastCheckedAt: provedAt }))

    // The abandoned sync finishing late stops at once and changes nothing.
    stuckHealth.resolve()
    await flushAsyncWork()
    expect(mocks.checkHealth).toHaveBeenCalledTimes(2)
    expect(readBlueBubblesRuntimeState("testagent")).toEqual(expect.objectContaining({ upstreamStatus: "ok", lastCheckedAt: provedAt }))
    closableServer.close()
  })

  it("starts the next catch-up where the last finished one ended when a sync is abandoned partway through", async () => {
    vi.useFakeTimers()
    const tempAgentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(tempAgentRoot)
    const startedAt = Date.now()
    const stuckPage = createDeferred<never[]>()
    mocks.checkHealth.mockResolvedValue(undefined)
    // Syncs at 0 s to 300 s finish; the one at 330 s hangs in catch-up and is abandoned two minutes later, at 450 s.
    mocks.listRecentMessages.mockImplementation(() => Date.now() - startedAt === 330_000 ? stuckPage.promise : Promise.resolve([]))
    const closableServer = createClosableServer()
    mocks.createServer.mockReturnValue(closableServer.server as any)

    const bluebubbles = await import("../../../senses/bluebubbles")
    bluebubbles.startBlueBubblesApp()
    await flushAsyncWork()
    await vi.advanceTimersByTimeAsync(450_000)
    await flushAsyncWork()

    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({ event: "senses.bluebubbles_runtime_sync_timeout" }))
    const starts = mocks.emitNervesEvent.mock.calls.map(([event]) => event).filter((event) => event.event === "senses.bluebubbles_catchup_start")
    // 90 s before the end of the last finished catch-up (300 s), not before the abandoned one's start (330 s).
    expect(starts.at(-1)!.meta.since).toBe(new Date(startedAt + 300_000 - 90_000).toISOString())
    closableServer.close()
  })

  it("keeps the outage lookback for half an hour after recovery so messages iMessage delivers late are still found", async () => {
    vi.useFakeTimers()
    const tempAgentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(tempAgentRoot)
    const { writeBlueBubblesRuntimeState, readBlueBubblesRuntimeState } = await import("../../../senses/bluebubbles/runtime-state")
    writeBlueBubblesRuntimeState("testagent", {
      upstreamStatus: "error",
      detail: "Cannot reach BlueBubbles",
      lastCheckedAt: new Date().toISOString(),
      pendingRecoveryCount: 0,
    })
    const recoveredAt = Date.now()
    // Sent four hours ago while the Mac was down; it lands in the Messages database two minutes after recovery.
    const lateMessage = makeCatchUpMessage({
      messageGuid: "late-landing-outage-guid",
      timestamp: recoveredAt - 4 * 60 * 60 * 1000,
      textForAgent: "sent while you were down",
    })
    mocks.checkHealth.mockResolvedValue(undefined)
    mocks.listRecentMessages.mockImplementation(() => Promise.resolve(Date.now() - recoveredAt >= 120_000 ? [lateMessage] : []))
    const closableServer = createClosableServer()
    mocks.createServer.mockReturnValue(closableServer.server as any)

    const bluebubbles = await import("../../../senses/bluebubbles")
    bluebubbles.startBlueBubblesApp()
    await flushAsyncWork()
    expect(readBlueBubblesRuntimeState("testagent")).toEqual(expect.objectContaining({
      upstreamStatus: "ok",
      recoveryLookbackUntil: new Date(recoveredAt + 30 * 60_000).toISOString(),
    }))
    await vi.advanceTimersByTimeAsync(150_000)
    await flushAsyncWork()

    const events = mocks.emitNervesEvent.mock.calls.map(([event]) => event)
    const starts = events.filter((event) => event.event === "senses.bluebubbles_catchup_start")
    expect(starts[0]).toEqual(expect.objectContaining({ level: "warn", meta: expect.objectContaining({ mode: "recovery" }) }))
    expect(starts.at(-1)!.meta).toEqual(expect.objectContaining({
      mode: "settling",
      since: new Date(recoveredAt - 24 * 60 * 60 * 1000).toISOString(),
    }))
    expect(events).toContainEqual(expect.objectContaining({
      level: "warn",
      event: "senses.bluebubbles_catchup_complete",
      meta: expect.objectContaining({ mode: "settling", queued: 1 }),
    }))
    // The queued recovery pass then turns it, so the agent sees and answers it.
    expect(mocks.runAgent).toHaveBeenCalledWith(
      expect.arrayContaining([expect.objectContaining({ role: "user", content: expect.stringContaining("sent while you were down") })]),
      expect.any(Object),
      "bluebubbles",
      expect.any(AbortSignal),
      expect.any(Object),
    )

    // Once the window closes, catch-ups return to the healthy overlap.
    await vi.advanceTimersByTimeAsync(30 * 60_000)
    await flushAsyncWork()
    const lastStart = mocks.emitNervesEvent.mock.calls.map(([event]) => event)
      .filter((event) => event.event === "senses.bluebubbles_catchup_start").at(-1)!
    expect(lastStart.meta.mode).toBe("healthy")
    expect(Date.parse(lastStart.meta.since)).toBeGreaterThan(Date.now() - 5 * 60_000)
    closableServer.close()
  })

  it("finds a message iMessage delivers minutes late with no webhook within one sync of it landing", async () => {
    vi.useFakeTimers()
    const tempAgentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(tempAgentRoot)
    const { writeBlueBubblesRuntimeState, readBlueBubblesRuntimeState } = await import("../../../senses/bluebubbles/runtime-state")
    const startedAt = Date.now()
    writeBlueBubblesRuntimeState("testagent", {
      upstreamStatus: "ok",
      detail: "upstream reachable",
      lastCheckedAt: new Date(startedAt).toISOString(),
      catchUpThrough: new Date(startedAt).toISOString(),
      catchUpRowId: 100,
      pendingRecoveryCount: 0,
    })
    // Sent a minute in; iMessage holds it and it lands in the Messages database at five minutes, with no webhook.
    const sentAt = startedAt + 60_000
    const landsAt = startedAt + 5 * 60_000
    const lateMessage = makeCatchUpMessage({ messageGuid: "late-no-webhook-guid", timestamp: sentAt, textForAgent: "landed late, no webhook" })
    const landed = () => Date.now() >= landsAt
    mocks.checkHealth.mockResolvedValue(undefined)
    mocks.listRecentMessages.mockImplementation(() => Promise.resolve(landed() ? [lateMessage] : []))
    mocks.listArrivalsAfter.mockImplementation(({ afterRowId }: { afterRowId?: number }) => Promise.resolve(
      landed() && afterRowId === 100 ? [{ rowId: 101, sentAt, fromMe: false }] : [],
    ))
    const closableServer = createClosableServer()
    mocks.createServer.mockReturnValue(closableServer.server as any)

    const bluebubbles = await import("../../../senses/bluebubbles")
    bluebubbles.startBlueBubblesApp()
    await flushAsyncWork()
    await vi.advanceTimersByTimeAsync(landsAt - startedAt - 1)
    await flushAsyncWork()
    expect(mocks.runAgent).not.toHaveBeenCalled()

    // The next sync after it lands finds it by arrival order and the agent gets it, though its sent time is long gone.
    await vi.advanceTimersByTimeAsync(31_000)
    await flushAsyncWork()
    const events = mocks.emitNervesEvent.mock.calls.map(([event]) => event)
    expect(events).toContainEqual(expect.objectContaining({
      level: "warn",
      event: "senses.bluebubbles_late_arrival_seen",
      meta: expect.objectContaining({ sentAt: new Date(sentAt).toISOString(), mode: "healthy" }),
    }))
    expect(events).toContainEqual(expect.objectContaining({
      level: "warn",
      event: "senses.bluebubbles_catchup_complete",
      meta: expect.objectContaining({ mode: "healthy", queued: 1 }),
    }))
    expect(mocks.runAgent).toHaveBeenCalledWith(
      expect.arrayContaining([expect.objectContaining({ role: "user", content: expect.stringContaining("landed late, no webhook") })]),
      expect.any(Object),
      "bluebubbles",
      expect.any(AbortSignal),
      expect.any(Object),
    )
    expect(readBlueBubblesRuntimeState("testagent").catchUpRowId).toBe(101)
    expect(mocks.listArrivalsAfter).toHaveBeenCalledWith({ afterRowId: 101, limit: 100, offset: 0 })
    closableServer.close()
  })

  it("starts the arrival cursor from the newest rows and keeps it when an arrival query fails", async () => {
    vi.useFakeTimers()
    const tempAgentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(tempAgentRoot)
    const { readBlueBubblesRuntimeState } = await import("../../../senses/bluebubbles/runtime-state")
    mocks.checkHealth.mockResolvedValue(undefined)
    const db = fakeArrivalDatabase([{ rowId: 7, sentAt: Date.now(), fromMe: true }, { rowId: 9, sentAt: Date.now(), fromMe: false }])
    const closableServer = createClosableServer()
    mocks.createServer.mockReturnValue(closableServer.server as any)

    const bluebubbles = await import("../../../senses/bluebubbles")
    bluebubbles.startBlueBubblesApp()
    await vi.advanceTimersByTimeAsync(1_000)
    await flushAsyncWork()
    // With no cursor yet, the newest page starts one, and nothing counts as late.
    expect(mocks.listArrivalsAfter).toHaveBeenCalledWith({ limit: 100, offset: 0 })
    expect(readBlueBubblesRuntimeState("testagent").catchUpRowId).toBe(9)
    expect(mocks.emitNervesEvent).not.toHaveBeenCalledWith(expect.objectContaining({ event: "senses.bluebubbles_late_arrival_seen" }))

    db.failNext(new Error("arrival query down"))
    await vi.advanceTimersByTimeAsync(30_000)
    await flushAsyncWork()
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      level: "warn",
      event: "senses.bluebubbles_catchup_error",
      meta: expect.objectContaining({ stage: "arrivals", reason: "arrival query down" }),
    }))
    expect(readBlueBubblesRuntimeState("testagent").catchUpRowId).toBe(9)

    // A failed sent-time page also holds it, so the next pass reads those arrivals again.
    db.add({ rowId: 10, sentAt: Date.now(), fromMe: true })
    mocks.listRecentMessages.mockRejectedValueOnce(new Error("page down"))
    await vi.advanceTimersByTimeAsync(30_000)
    await flushAsyncWork()
    expect(readBlueBubblesRuntimeState("testagent").catchUpRowId).toBe(9)

    db.failNext("arrival query refused")
    await vi.advanceTimersByTimeAsync(30_000)
    await flushAsyncWork()
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_catchup_error",
      meta: expect.objectContaining({ stage: "arrivals", reason: "arrival query refused" }),
    }))
    await vi.advanceTimersByTimeAsync(30_000)
    await flushAsyncWork()
    expect(readBlueBubblesRuntimeState("testagent").catchUpRowId).toBe(10)
    closableServer.close()
  })

  it("reads a backlog of arrivals oldest first, so a late message among the oldest is found however many came after it", async () => {
    vi.useFakeTimers()
    const tempAgentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(tempAgentRoot)
    const { writeBlueBubblesRuntimeState, readBlueBubblesRuntimeState } = await import("../../../senses/bluebubbles/runtime-state")
    const startedAt = Date.now()
    writeBlueBubblesRuntimeState("testagent", {
      upstreamStatus: "ok",
      detail: "upstream reachable",
      catchUpThrough: new Date(startedAt).toISOString(),
      catchUpRowId: 100,
      pendingRecoveryCount: 0,
    })
    // After hours away, 2,500 rows landed: the first one is a late message from the person, then the agent's own,
    // with a hole of deleted rows in the middle.
    const sentAt = startedAt - 2 * 60 * 60_000
    const backlog = [
      { rowId: 101, sentAt, fromMe: false },
      ...Array.from({ length: 2_499 }, (_, index) => ({ rowId: 102 + index + (index >= 1_000 ? 300 : 0), sentAt: startedAt - 1_000 + index, fromMe: true })),
    ]
    fakeArrivalDatabase(backlog)
    mocks.listRecentMessages.mockImplementation(({ offset }: { offset: number }) => Promise.resolve(
      offset === 0 ? [makeCatchUpMessage({ messageGuid: "late-backlog-guid", timestamp: sentAt, textForAgent: "first of the backlog" })] : [],
    ))
    mocks.checkHealth.mockResolvedValue(undefined)
    const closableServer = createClosableServer()
    mocks.createServer.mockReturnValue(closableServer.server as any)

    const bluebubbles = await import("../../../senses/bluebubbles")
    bluebubbles.startBlueBubblesApp()
    await vi.advanceTimersByTimeAsync(1_000)
    await flushAsyncWork()

    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_late_arrival_seen",
      meta: expect.objectContaining({ sentAt: new Date(sentAt).toISOString() }),
    }))
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_catchup_complete",
      meta: expect.objectContaining({ queued: 1 }),
    }))
    // One pass reads a bounded number of pages, and stops where it read to; the next pass carries on from there.
    const afterFirst = readBlueBubblesRuntimeState("testagent").catchUpRowId!
    expect(afterFirst).toBeGreaterThan(101)
    expect(afterFirst).toBeLessThan(2_900)
    for (let pass = 0; pass < 4; pass++) {
      await vi.advanceTimersByTimeAsync(30_000)
      await flushAsyncWork()
    }
    expect(readBlueBubblesRuntimeState("testagent").catchUpRowId).toBe(2_900)
    closableServer.close()
  })

  it("keeps the arrival cursor moving when the sent-time scan reaches its page limit", async () => {
    vi.useFakeTimers()
    const tempAgentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(tempAgentRoot)
    const { writeBlueBubblesRuntimeState, readBlueBubblesRuntimeState } = await import("../../../senses/bluebubbles/runtime-state")
    writeBlueBubblesRuntimeState("testagent", {
      upstreamStatus: "ok",
      detail: "upstream reachable",
      catchUpThrough: new Date().toISOString(),
      catchUpRowId: 100,
      pendingRecoveryCount: 0,
    })
    fakeArrivalDatabase([{ rowId: 101, sentAt: Date.now() - 20 * 60 * 60_000, fromMe: false }])
    const fullPage = Array.from({ length: 50 }, (_, index) => ({ kind: "read", messageGuid: `read-${index}` }))
    mocks.listRecentMessages.mockResolvedValue(fullPage)
    mocks.checkHealth.mockResolvedValue(undefined)
    const closableServer = createClosableServer()
    mocks.createServer.mockReturnValue(closableServer.server as any)

    const bluebubbles = await import("../../../senses/bluebubbles")
    bluebubbles.startBlueBubblesApp()
    await vi.advanceTimersByTimeAsync(1_000)
    await flushAsyncWork()

    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_catchup_error",
      message: "bluebubbles upstream catch-up reached the bounded page limit",
    }))
    // The limit is logged, and it must not pin every later pass to the same day-old window.
    expect(readBlueBubblesRuntimeState("testagent").catchUpRowId).toBe(101)
    closableServer.close()
  })

  it("starts the arrival cursor again when the Messages database is rebuilt with lower ROWIDs", async () => {
    vi.useFakeTimers()
    const tempAgentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(tempAgentRoot)
    const { writeBlueBubblesRuntimeState, readBlueBubblesRuntimeState } = await import("../../../senses/bluebubbles/runtime-state")
    const startedAt = Date.now()
    writeBlueBubblesRuntimeState("testagent", {
      upstreamStatus: "ok",
      detail: "upstream reachable",
      catchUpThrough: new Date(startedAt).toISOString(),
      catchUpRowId: 5_000,
      pendingRecoveryCount: 0,
    })
    const db = fakeArrivalDatabase([{ rowId: 30, sentAt: startedAt - 60_000, fromMe: true }])
    mocks.checkHealth.mockResolvedValue(undefined)
    const closableServer = createClosableServer()
    mocks.createServer.mockReturnValue(closableServer.server as any)

    const bluebubbles = await import("../../../senses/bluebubbles")
    bluebubbles.startBlueBubblesApp()
    await vi.advanceTimersByTimeAsync(1_000)
    await flushAsyncWork()
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      level: "warn",
      event: "senses.bluebubbles_arrival_cursor_reset",
      meta: { fromRowId: 5_000, toRowId: 30 },
    }))
    expect(readBlueBubblesRuntimeState("testagent").catchUpRowId).toBe(30)

    // A message that then lands late is found by the new cursor.
    const sentAt = Date.now() - 10 * 60_000
    db.add({ rowId: 31, sentAt, fromMe: false })
    await vi.advanceTimersByTimeAsync(30_000)
    await flushAsyncWork()
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_late_arrival_seen",
      meta: expect.objectContaining({ sentAt: new Date(sentAt).toISOString() }),
    }))
    expect(readBlueBubblesRuntimeState("testagent").catchUpRowId).toBe(31)
    closableServer.close()
  })

  it("stops a catch-up cut short by shutdown during its arrival query without counting a failure", async () => {
    vi.useFakeTimers()
    const tempAgentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(tempAgentRoot)
    mocks.checkHealth.mockResolvedValue(undefined)
    const closableServer = createClosableServer()
    mocks.createServer.mockReturnValue(closableServer.server as any)
    mocks.listArrivalsAfter.mockImplementation(() => {
      closableServer.close()
      return Promise.reject(new Error("socket closed"))
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    bluebubbles.startBlueBubblesApp()
    await vi.advanceTimersByTimeAsync(1_000)
    await flushAsyncWork()

    expect(mocks.listArrivalsAfter).toHaveBeenCalledTimes(1)
    expect(mocks.listRecentMessages).not.toHaveBeenCalled()
    expect(mocks.emitNervesEvent).not.toHaveBeenCalledWith(expect.objectContaining({ event: "senses.bluebubbles_catchup_error" }))
  })

  it("still reaches back to the outage when the recovery pass is cut short before it finishes", async () => {
    vi.useFakeTimers()
    const tempAgentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(tempAgentRoot)
    const { writeBlueBubblesRuntimeState, readBlueBubblesRuntimeState } = await import("../../../senses/bluebubbles/runtime-state")
    writeBlueBubblesRuntimeState("testagent", {
      upstreamStatus: "error",
      detail: "Cannot reach BlueBubbles",
      lastCheckedAt: new Date().toISOString(),
      pendingRecoveryCount: 0,
    })
    const recoveredAt = Date.now()
    const stuckPage = createDeferred<never[]>()
    mocks.checkHealth.mockResolvedValue(undefined)
    // The recovery pass hangs in catch-up and is abandoned, as a restart would cut it short.
    mocks.listRecentMessages.mockImplementation(() => Date.now() === recoveredAt ? stuckPage.promise : Promise.resolve([]))
    const closableServer = createClosableServer()
    mocks.createServer.mockReturnValue(closableServer.server as any)

    const bluebubbles = await import("../../../senses/bluebubbles")
    bluebubbles.startBlueBubblesApp()
    await flushAsyncWork()
    // Upstream already reads ok mid-pass, so the window has to be open already.
    expect(readBlueBubblesRuntimeState("testagent")).toEqual(expect.objectContaining({
      upstreamStatus: "ok",
      recoveryLookbackSince: new Date(recoveredAt - 24 * 60 * 60 * 1000).toISOString(),
      recoveryLookbackUntil: new Date(recoveredAt + 30 * 60_000).toISOString(),
    }))
    await vi.advanceTimersByTimeAsync(180_000)
    await flushAsyncWork()

    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({ event: "senses.bluebubbles_runtime_sync_timeout" }))
    const starts = mocks.emitNervesEvent.mock.calls.map(([event]) => event).filter((event) => event.event === "senses.bluebubbles_catchup_start")
    expect(starts.at(-1)!.meta).toEqual(expect.objectContaining({
      mode: "settling",
      since: new Date(recoveredAt - 24 * 60 * 60 * 1000).toISOString(),
    }))
    closableServer.close()
  })

  it("lets a slow catch-up that keeps making progress finish, however long it takes", async () => {
    vi.useFakeTimers()
    const tempAgentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(tempAgentRoot)
    mocks.checkHealth.mockResolvedValue(undefined)
    // A backlog of full pages from a server that takes 25 s for each: 20 pages, over eight minutes in all.
    const fullPage = Array.from({ length: 50 }, (_, index) => ({ kind: "read", messageGuid: `read-${index}` }))
    mocks.listRecentMessages.mockImplementation(() => new Promise((resolve) => setTimeout(() => resolve(fullPage), 25_000)))
    const closableServer = createClosableServer()
    mocks.createServer.mockReturnValue(closableServer.server as any)
    const { readBlueBubblesRuntimeState } = await import("../../../senses/bluebubbles/runtime-state")

    const bluebubbles = await import("../../../senses/bluebubbles")
    bluebubbles.startBlueBubblesApp()
    await vi.advanceTimersByTimeAsync(500_000)
    await flushAsyncWork()

    expect(mocks.emitNervesEvent).not.toHaveBeenCalledWith(expect.objectContaining({ event: "senses.bluebubbles_runtime_sync_timeout" }))
    expect(mocks.listRecentMessages).toHaveBeenCalledTimes(20)
    expect(readBlueBubblesRuntimeState("testagent").catchUpThrough).toBeDefined()
    closableServer.close()
  })

  it("logs a setup failure even while the previous sync had already failed", async () => {
    vi.useFakeTimers()
    const tempAgentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(tempAgentRoot)
    const { writeBlueBubblesRuntimeState } = await import("../../../senses/bluebubbles/runtime-state")
    writeBlueBubblesRuntimeState("testagent", { upstreamStatus: "error", detail: "Cannot reach BlueBubbles", lastCheckedAt: new Date().toISOString(), pendingRecoveryCount: 0 })
    const createClient = vi.fn()
      .mockReturnValueOnce({})
      .mockImplementationOnce(() => { throw new Error("client setup failed") })
    const closableServer = createClosableServer()
    mocks.createServer.mockReturnValue(closableServer.server as any)

    const bluebubbles = await import("../../../senses/bluebubbles")
    bluebubbles.startBlueBubblesApp({ createClient } as any)
    await flushAsyncWork()

    // A failed probe logs itself; a setup failure does not, so it is never folded into the streak.
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_runtime_sync_failed",
      meta: { reason: "client setup failed", probePassed: false },
    }))
    closableServer.close()
  })

  it("reports runtime sync setup failures and releases the single-flight slot", async () => {
    vi.useFakeTimers()
    const closableServer = createClosableServer()
    mocks.createServer.mockReturnValue(closableServer.server as any)
    const createClient = vi.fn()
      .mockReturnValueOnce({})
      .mockImplementationOnce(() => { throw new Error("runtime sync setup failed") })
      .mockReturnValue({
        checkHealth: mocks.checkHealth,
        listRecentMessages: mocks.listRecentMessages,
      })

    const tempAgentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(tempAgentRoot)
    const { readBlueBubblesRuntimeState } = await import("../../../senses/bluebubbles/runtime-state")
    const bluebubbles = await import("../../../senses/bluebubbles")
    bluebubbles.startBlueBubblesApp({ createClient } as any)
    await flushAsyncWork()

    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      level: "warn",
      event: "senses.bluebubbles_runtime_sync_failed",
      meta: { reason: "runtime sync setup failed", probePassed: false },
    }))
    // A setup failure is a failed sync like any other: it writes an error proof, so the daemon never takes the
    // listener for stuck and restarts it over a fault a restart cannot fix.
    expect(readBlueBubblesRuntimeState("testagent")).toEqual(expect.objectContaining({ upstreamStatus: "error", detail: "runtime sync setup failed" }))
    // The failed sync is retried after 5 s, then the 30 s interval runs one more. Each sync creates two clients.
    await vi.advanceTimersByTimeAsync(30_000)
    expect(createClient).toHaveBeenCalledTimes(6)
    expect(mocks.checkHealth).toHaveBeenCalledTimes(2)
    closableServer.close()
  })

  it("reports non-Error runtime sync setup failures", async () => {
    vi.useFakeTimers()
    const closableServer = createClosableServer()
    mocks.createServer.mockReturnValue(closableServer.server as any)
    const createClient = vi.fn()
      .mockReturnValueOnce({})
      .mockImplementationOnce(() => { throw "runtime sync string failure" })

    const bluebubbles = await import("../../../senses/bluebubbles")
    bluebubbles.startBlueBubblesApp({ createClient } as any)
    await flushAsyncWork()

    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      level: "warn",
      event: "senses.bluebubbles_runtime_sync_failed",
      meta: { reason: "runtime sync string failure", probePassed: false },
    }))
    closableServer.close()
  })

  it("suppresses a non-Error runtime sync failure that lands after server close", async () => {
    vi.useFakeTimers()
    const tempAgentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(tempAgentRoot)
    const closableServer = createClosableServer()
    mocks.createServer.mockReturnValue(closableServer.server as any)
    const lateFailure = createDeferred<void>()
    const createClient = vi.fn()
      .mockReturnValueOnce({})
      .mockReturnValueOnce({ checkHealth: () => lateFailure.promise, listRecentMessages: mocks.listRecentMessages })
    const { getBlueBubblesRuntimeStatePath } = await import("../../../senses/bluebubbles/runtime-state")

    const bluebubbles = await import("../../../senses/bluebubbles")
    bluebubbles.startBlueBubblesApp({ createClient } as any)
    closableServer.close()
    lateFailure.reject("closed runtime sync failure")
    await flushAsyncWork()

    expect(mocks.emitNervesEvent).not.toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_runtime_sync_failed",
      meta: expect.objectContaining({ reason: "closed runtime sync failure" }),
    }))
    expect(fs.existsSync(getBlueBubblesRuntimeStatePath("testagent"))).toBe(false)
    expect(vi.getTimerCount()).toBe(0)
  })

  it("does not rearm recovery when startup sync completes after server close", async () => {
    vi.useFakeTimers()
    const startupHealth = createDeferred<void>()
    mocks.checkHealth.mockReturnValueOnce(startupHealth.promise)
    const closableServer = createClosableServer()
    mocks.createServer.mockReturnValue(closableServer.server as any)

    const bluebubbles = await import("../../../senses/bluebubbles")
    bluebubbles.startBlueBubblesApp()
    expect(vi.getTimerCount()).toBe(2)

    closableServer.close()
    expect(vi.getTimerCount()).toBe(0)
    startupHealth.resolve()
    await flushAsyncWork()

    expect(vi.getTimerCount()).toBe(0)
    expect(mocks.repairEvent).not.toHaveBeenCalled()
    expect(mocks.runAgent).not.toHaveBeenCalled()
  })

  it("allocates a periodic catch-up range before its health probe can yield to live ingress", async () => {
    vi.useFakeTimers()
    vi.setSystemTime(new Date("2026-08-13T12:00:00.000Z"))
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    const periodicHealth = createDeferred<void>()
    mocks.checkHealth
      .mockResolvedValueOnce(undefined)
      .mockReturnValueOnce(periodicHealth.promise)
    mocks.listRecentMessages
      .mockResolvedValueOnce([])
      .mockResolvedValueOnce([makeCatchUpMessage({
        messageGuid: "OLDER-DURING-PERIODIC-HEALTH",
        timestamp: Date.now() - 60_000,
        textForAgent: "older periodic backlog",
      })])
    const closableServer = createClosableServer()
    mocks.createServer.mockReturnValue(closableServer.server as any)

    const bluebubbles = await import("../../../senses/bluebubbles")
    bluebubbles.startBlueBubblesApp()
    await flushAsyncWork()
    await vi.advanceTimersByTimeAsync(30_000)
    expect(mocks.checkHealth).toHaveBeenCalledTimes(2)

    await bluebubbles.handleBlueBubblesEvent({
      ...dmTopLevelPayload,
      data: {
        ...dmTopLevelPayload.data,
        guid: "LIVE-DURING-PERIODIC-HEALTH",
        text: "newer live ingress",
      },
    })
    expect(mocks.sendText).toHaveBeenCalledTimes(1)

    periodicHealth.resolve()
    await flushAsyncWork()
    const recovery = await bluebubbles.recoverCapturedBlueBubblesInboundMessages()
    expect(recovery).toEqual(expect.objectContaining({ recovered: 0, failed: 0 }))
    expect(mocks.sendText).toHaveBeenCalledTimes(1)
    closableServer.close()
  })

  it("does not start an acknowledged webhook turn after runtime shutdown", async () => {
    vi.useFakeTimers()
    const closableServer = createClosableServer()
    let handler: ((req: any, res: any) => Promise<void>) | undefined
    mocks.createServer.mockImplementation((candidate: any) => {
      handler = candidate
      return closableServer.server
    })
    const bluebubbles = await import("../../../senses/bluebubbles")
    bluebubbles.startBlueBubblesApp()
    if (!handler) throw new Error("expected webhook handler")
    const response = createMockResponse()

    await handler(
      createMockRequest("POST", "/bluebubbles-webhook?password=secret-token", {
        ...dmTopLevelPayload,
        data: {
          ...dmTopLevelPayload.data,
          guid: "ACKNOWLEDGED-BEFORE-SHUTDOWN",
          text: "captured but not started",
        },
      }),
      response.res,
    )
    await response.done
    expect(response.res.statusCode).toBe(200)
    closableServer.close()
    await vi.advanceTimersByTimeAsync(0)
    await flushAsyncWork()

    expect(mocks.runAgent).not.toHaveBeenCalled()
    expect(mocks.sendText).not.toHaveBeenCalled()
    expect(mocks.writeSemanticHandled).not.toHaveBeenCalled()
  })

  it("suppresses an active webhook's lifecycle rejection after shutdown", async () => {
    vi.useFakeTimers()
    const lifecycle = new AbortController()
    const releaseAgent = createDeferred<void>()
    mocks.runAgent.mockImplementationOnce(async (_messages: any, callbacks: any) => {
      callbacks.onModelStart()
      await releaseAgent.promise
      callbacks.onTextChunk("late webhook answer")
      return {
        outcome: "settled",
        completion: { answer: "late webhook answer", intent: "complete" },
        usage: { input_tokens: 10, output_tokens: 5, reasoning_tokens: 0, total_tokens: 15 },
      }
    })
    const bluebubbles = await import("../../../senses/bluebubbles")
    const handler = bluebubbles.createBlueBubblesWebhookHandler({}, {
      lifecycleSignal: lifecycle.signal,
    })
    const response = createMockResponse()

    await handler(
      createMockRequest("POST", "/bluebubbles-webhook?password=secret-token", {
        ...dmTopLevelPayload,
        data: {
          ...dmTopLevelPayload.data,
          guid: "WEBHOOK-ACTIVE-AT-SHUTDOWN",
          text: "abort this active webhook turn",
        },
      }),
      response.res,
    )
    await response.done
    for (let attempt = 0; attempt < 10 && mocks.runAgent.mock.calls.length === 0; attempt++) {
      await vi.advanceTimersByTimeAsync(0)
      await flushAsyncWork()
    }
    expect(mocks.runAgent).toHaveBeenCalledTimes(1)

    lifecycle.abort(new Error("webhook runtime shutdown"))
    await vi.advanceTimersByTimeAsync(0)
    await flushAsyncWork()
    releaseAgent.resolve()
    await flushAsyncWork()

    expect(mocks.sendText).not.toHaveBeenCalled()
    expect(mocks.emitNervesEvent).not.toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_webhook_async_error",
    }))
  })

  it("does not enter the shared pipeline when shutdown lands during trust-context lookup", async () => {
    vi.useFakeTimers()
    const lifecycle = new AbortController()
    const shutdown = new Error("trust-context shutdown")
    const releaseFriends = createDeferred<any[]>()
    mocks.resolveContext.mockResolvedValueOnce({
      ...defaultFriendContext,
      friend: {
        ...defaultFriendContext.friend,
        trustLevel: "acquaintance",
        externalIds: [{ provider: "imessage-handle", externalId: "group:shared-family" }],
      },
    })
    mocks.listAll.mockReturnValueOnce(releaseFriends.promise)
    const bluebubbles = await import("../../../senses/bluebubbles")
    const handler = bluebubbles.createBlueBubblesWebhookHandler({}, {
      lifecycleSignal: lifecycle.signal,
    })
    const response = createMockResponse()

    await handler(
      createMockRequest("POST", "/bluebubbles-webhook?password=secret-token", {
        ...dmTopLevelPayload,
        data: {
          ...dmTopLevelPayload.data,
          guid: "SHUTDOWN-DURING-TRUST-CONTEXT",
          text: "do not start after shutdown",
        },
      }),
      response.res,
    )
    await response.done
    for (let attempt = 0; attempt < 10 && mocks.listAll.mock.calls.length === 0; attempt++) {
      await vi.advanceTimersByTimeAsync(0)
      await flushAsyncWork()
    }
    expect(mocks.listAll).toHaveBeenCalledTimes(1)

    lifecycle.abort(shutdown)
    releaseFriends.resolve([])
    await vi.advanceTimersByTimeAsync(0)
    await flushAsyncWork()

    expect(mocks.handleInboundTurn).not.toHaveBeenCalled()
    expect(mocks.runAgent).not.toHaveBeenCalled()
    expect(mocks.sendText).not.toHaveBeenCalled()
    expect(mocks.emitNervesEvent).not.toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_webhook_async_error",
    }))
  })

  it("does not enter the shared pipeline when a newer turn supersedes trust-context lookup", async () => {
    vi.useFakeTimers()
    const releaseFriends = createDeferred<any[]>()
    mocks.resolveContext
      .mockResolvedValueOnce({
        ...defaultFriendContext,
        friend: {
          ...defaultFriendContext.friend,
          trustLevel: "acquaintance",
          externalIds: [{ provider: "imessage-handle", externalId: "group:shared-family" }],
        },
      })
      .mockResolvedValueOnce(defaultFriendContext)
    mocks.listAll.mockReturnValueOnce(releaseFriends.promise)
    const bluebubbles = await import("../../../senses/bluebubbles")
    const older = bluebubbles.handleBlueBubblesEvent({
      ...dmTopLevelPayload,
      data: {
        ...dmTopLevelPayload.data,
        guid: "OLDER-TRUST-CONTEXT-TURN",
        text: "older trust context turn",
      },
    })
    for (let attempt = 0; attempt < 10 && mocks.listAll.mock.calls.length === 0; attempt++) {
      await vi.advanceTimersByTimeAsync(0)
      await flushAsyncWork()
    }
    expect(mocks.listAll).toHaveBeenCalledTimes(1)

    const newer = bluebubbles.handleBlueBubblesEvent({
      ...dmTopLevelPayload,
      data: {
        ...dmTopLevelPayload.data,
        guid: "NEWER-TRUST-CONTEXT-TURN",
        text: "newer trust context turn",
      },
    })
    await vi.advanceTimersByTimeAsync(0)
    await flushAsyncWork()

    await expect(older).resolves.toEqual(expect.objectContaining({
      notifiedAgent: false,
      reason: "superseded",
    }))
    await expect(newer).resolves.toEqual(expect.objectContaining({ notifiedAgent: true }))
    releaseFriends.resolve([])
    expect(mocks.handleInboundTurn).toHaveBeenCalledTimes(1)
    expect(mocks.runAgent).toHaveBeenCalledTimes(1)
    expect(mocks.sendText).toHaveBeenCalledTimes(1)
  })

  it("stops setup when shutdown lands during reply-context lookup", async () => {
    vi.useFakeTimers()
    const lifecycle = new AbortController()
    const shutdown = new Error("reply-context shutdown")
    mocks.getMessageText.mockImplementationOnce(async () => {
      lifecycle.abort(shutdown)
      return null
    })
    const bluebubbles = await import("../../../senses/bluebubbles")
    const handler = bluebubbles.createBlueBubblesWebhookHandler({}, {
      lifecycleSignal: lifecycle.signal,
    })
    const response = createMockResponse()

    await handler(
      createMockRequest("POST", "/bluebubbles-webhook?password=secret-token", dmThreadPayload),
      response.res,
    )
    await response.done
    await vi.advanceTimersByTimeAsync(0)
    await flushAsyncWork()

    expect(mocks.getMessageText).toHaveBeenCalledTimes(1)
    expect(mocks.runAgent).not.toHaveBeenCalled()
    expect(mocks.sendText).not.toHaveBeenCalled()
    expect(mocks.emitNervesEvent).not.toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_webhook_async_error",
    }))
  })

  it("aborts an active pre-transport recovery when runtime shutdown begins", async () => {
    vi.useFakeTimers()
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    const capture = await queueStoredSemanticCapture({
      ...dmTopLevelPayload,
      data: {
        ...dmTopLevelPayload.data,
        guid: "RECOVERY-ACTIVE-AT-SHUTDOWN",
        text: "must remain pending",
      },
    })
    const releaseAgent = createDeferred<void>()
    mocks.runAgent.mockImplementationOnce(async (_messages: any, callbacks: any) => {
      callbacks.onModelStart()
      await releaseAgent.promise
      callbacks.onTextChunk("late old-runtime answer")
      return {
        outcome: "settled",
        completion: { answer: "late old-runtime answer", intent: "complete" },
        usage: { input_tokens: 10, output_tokens: 5, reasoning_tokens: 0, total_tokens: 15 },
      }
    })
    const closableServer = createClosableServer()
    mocks.createServer.mockReturnValue(closableServer.server as any)
    const bluebubbles = await import("../../../senses/bluebubbles")
    bluebubbles.startBlueBubblesApp()
    await flushAsyncWork()
    await vi.advanceTimersByTimeAsync(1_000)
    await waitFor(() => mocks.runAgent.mock.calls.length === 1)

    closableServer.close()
    releaseAgent.resolve()
    await flushAsyncWork()

    expect(mocks.sendText).not.toHaveBeenCalled()
    expect(mocks.semanticHandled.has(capture.keyHash)).toBe(false)
  })

  it("lets an already-invoked final transport settle during runtime shutdown", async () => {
    vi.useFakeTimers()
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    const capture = await queueStoredSemanticCapture({
      ...dmTopLevelPayload,
      data: {
        ...dmTopLevelPayload.data,
        guid: "RECOVERY-SEND-INVOKED-AT-SHUTDOWN",
        text: "finish only the transport already in flight",
      },
    })
    const finalSend = createDeferred<{ messageGuid: string }>()
    mocks.sendText.mockReturnValueOnce(finalSend.promise)
    const closableServer = createClosableServer()
    mocks.createServer.mockReturnValue(closableServer.server as any)
    const bluebubbles = await import("../../../senses/bluebubbles")
    bluebubbles.startBlueBubblesApp()
    await flushAsyncWork()
    await vi.advanceTimersByTimeAsync(1_000)
    for (let attempt = 0; attempt < 10 && mocks.sendText.mock.calls.length === 0; attempt++) {
      await vi.advanceTimersByTimeAsync(0)
      await flushAsyncWork()
    }
    expect(mocks.sendText).toHaveBeenCalledTimes(1)

    closableServer.close()
    finalSend.resolve({ messageGuid: "settled-after-shutdown" })
    await vi.advanceTimersByTimeAsync(0)
    await flushAsyncWork()

    expect(mocks.sendText).toHaveBeenCalledTimes(1)
    expect(mocks.semanticHandled.get(capture.keyHash)).toEqual(expect.objectContaining({
      outcome: "message_completed",
    }))
  })

  it("surfaces stalled live turns in runtime state detail", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    const { beginBlueBubblesActiveTurn } = await import("../../../senses/bluebubbles/active-turns")
    beginBlueBubblesActiveTurn("testagent", makeCatchUpMessage({ messageGuid: "runtime-stalled-guid" }))
    const activeTurnDir = path.join(tempAgentRoot, "state", "senses", "bluebubbles", "active-turns")
    const activeTurnPath = path.join(activeTurnDir, fs.readdirSync(activeTurnDir)[0])
    const entry = JSON.parse(fs.readFileSync(activeTurnPath, "utf-8"))
    fs.writeFileSync(
      activeTurnPath,
      JSON.stringify({ ...entry, startedAt: new Date(Date.now() - 360_000).toISOString() }, null, 2) + "\n",
      "utf-8",
    )

    const closableServer = createClosableServer()
    mocks.createServer.mockReturnValue(closableServer.server as any)

    const bluebubbles = await import("../../../senses/bluebubbles")
    bluebubbles.startBlueBubblesApp()
    await flushAsyncWork()

    const runtimePath = path.join(tempAgentRoot, "state", "senses", "bluebubbles", "runtime.json")
    await waitFor(() => fs.existsSync(runtimePath)
      && JSON.parse(fs.readFileSync(runtimePath, "utf-8")).detail.includes("live turn appears stalled"))
    expect(JSON.parse(fs.readFileSync(runtimePath, "utf-8"))).toEqual(
      expect.objectContaining({
        upstreamStatus: "ok",
        detail: "iMessage live turn appears stalled; 1 active turn(s) older than 300000ms",
        activeTurnCount: 1,
        stalledTurnCount: 1,
      }),
    )
    closableServer.close()
  })

  it("surfaces a reply stuck waiting for permission to send in runtime state detail", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    const activeTurns = await import("../../../senses/bluebubbles/active-turns")
    const turnId = activeTurns.beginBlueBubblesActiveTurn("testagent", makeCatchUpMessage({ messageGuid: "runtime-admission-guid" }))
    activeTurns.noteBlueBubblesActiveTurnAdmissionWait("testagent", turnId, new Date(Date.now() - 90_000).toISOString())

    const closableServer = createClosableServer()
    mocks.createServer.mockReturnValue(closableServer.server as any)

    const bluebubbles = await import("../../../senses/bluebubbles")
    bluebubbles.startBlueBubblesApp()
    await flushAsyncWork()

    const runtimePath = path.join(tempAgentRoot, "state", "senses", "bluebubbles", "runtime.json")
    await waitFor(() => fs.existsSync(runtimePath)
      && JSON.parse(fs.readFileSync(runtimePath, "utf-8")).detail.includes("waiting for permission to send"))
    expect(JSON.parse(fs.readFileSync(runtimePath, "utf-8")).detail)
      .toMatch(/^iMessage reply stalled; 1 turn\(s\) waiting for permission to send for 9\ds$/)
    closableServer.close()
  })

  it("surfaces active live turns in runtime state before they reach the stall threshold", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    const { beginBlueBubblesActiveTurn } = await import("../../../senses/bluebubbles/active-turns")
    beginBlueBubblesActiveTurn("testagent", makeCatchUpMessage({ messageGuid: "runtime-active-guid" }))

    const closableServer = createClosableServer()
    mocks.createServer.mockReturnValue(closableServer.server as any)

    const bluebubbles = await import("../../../senses/bluebubbles")
    bluebubbles.startBlueBubblesApp()
    await flushAsyncWork()

    const runtimePath = path.join(tempAgentRoot, "state", "senses", "bluebubbles", "runtime.json")
    await waitFor(() => fs.existsSync(runtimePath)
      && JSON.parse(fs.readFileSync(runtimePath, "utf-8")).detail.includes("live turn(s) active"))
    expect(JSON.parse(fs.readFileSync(runtimePath, "utf-8"))).toEqual(
      expect.objectContaining({
        upstreamStatus: "ok",
        detail: "upstream reachable; 1 live turn(s) active",
        activeTurnCount: 1,
        stalledTurnCount: 0,
      }),
    )
    closableServer.close()
  })

  it("counts only unhandled v1 semantic captures as pending recovery during runtime sync", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)

    await queueStoredSemanticCaptureFromEvent(makeCatchUpMessage({
      messageGuid: "captured-runtime-pending-guid",
      textForAgent: "captured runtime pending",
    }))
    const handled = await queueStoredSemanticCaptureFromEvent(makeCatchUpMessage({
      messageGuid: "captured-runtime-processed-guid",
      textForAgent: "captured runtime processed",
    }))
    mocks.semanticHandled.set(handled.keyHash, {
      schemaVersion: 1,
      canonicalKey: handled.canonicalKey,
      keyHash: handled.keyHash,
      handledAt: "2026-07-30T18:01:00.000Z",
      outcome: "message_completed",
      detailCode: null,
    })

    const closableServer = createClosableServer()
    mocks.createServer.mockReturnValue(closableServer.server as any)

    const bluebubbles = await import("../../../senses/bluebubbles")
    bluebubbles.startBlueBubblesApp()
    await flushAsyncWork()

    const runtimePath = path.join(tempAgentRoot, "state", "senses", "bluebubbles", "runtime.json")
    await waitFor(() => fs.existsSync(runtimePath)
      && JSON.parse(fs.readFileSync(runtimePath, "utf-8")).detail.includes("without a reply or recorded outcome"))
    expect(JSON.parse(fs.readFileSync(runtimePath, "utf-8"))).toEqual(
      expect.objectContaining({
        upstreamStatus: "ok",
        detail: expect.stringMatching(/^upstream reachable but iMessage is not caught up; 1 message\(s\) without a reply or recorded outcome, oldest \d+s$/),
        pendingRecoveryCount: 1,
      }),
    )
    expect(mocks.repairEvent).not.toHaveBeenCalled()
    expect(mocks.runAgent).not.toHaveBeenCalled()
    closableServer.close()
  })

  it("does not promote old captured inbound sidecars into pending or handled authority when the session advanced", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)

    const staleCaptured = makeCatchUpMessage({
      messageGuid: "captured-superseded-guid",
      timestamp: Date.parse("2026-04-24T23:20:14.289Z"),
      textForAgent: "captured message from a stale recovery window",
    })
    const { recordBlueBubblesInbound } = await import("../../../senses/bluebubbles/inbound-log")
    recordBlueBubblesInbound("testagent", staleCaptured, "webhook")
    const { sanitizeKey } = await import("../../../heart/config")

    const sessionFilePath = path.join(
      tempAgentRoot,
      "state",
      "sessions",
      "friend-uuid",
      "bluebubbles",
      `${sanitizeKey(staleCaptured.chat.sessionKey)}.json`,
    )
    fs.mkdirSync(path.dirname(sessionFilePath), { recursive: true })
    fs.writeFileSync(sessionFilePath, "{}\n", "utf-8")
    mocks.loadSession.mockImplementation((filePath: string) => {
      if (filePath !== sessionFilePath) return null
      return {
        messages: [],
        events: [
          {
            role: "assistant",
            time: { recordedAt: "2026-04-24T23:30:14.289Z" },
          },
        ],
      } as any
    })

    const closableServer = createClosableServer()
    mocks.createServer.mockReturnValue(closableServer.server as any)

    const bluebubbles = await import("../../../senses/bluebubbles")
    bluebubbles.startBlueBubblesApp()
    await flushAsyncWork()
    closableServer.close()

    const runtimePath = path.join(tempAgentRoot, "state", "senses", "bluebubbles", "runtime.json")
    await waitFor(() => fs.existsSync(runtimePath)
      && JSON.parse(fs.readFileSync(runtimePath, "utf-8")).detail === "upstream reachable")
    expect(JSON.parse(fs.readFileSync(runtimePath, "utf-8"))).toEqual(
      expect.objectContaining({
        upstreamStatus: "ok",
        detail: "upstream reachable",
        pendingRecoveryCount: 0,
      }),
    )
    expect(mocks.repairEvent).not.toHaveBeenCalled()
    expect(mocks.runAgent).not.toHaveBeenCalled()
    const { hasProcessedBlueBubblesMessage } = await import("../../../senses/bluebubbles/processed-log")
    expect(hasProcessedBlueBubblesMessage("testagent", staleCaptured.chat.sessionKey, staleCaptured.messageGuid)).toBe(false)
    expect(mocks.acquireSemanticClaim).not.toHaveBeenCalled()
    expect(mocks.writeSemanticHandled).not.toHaveBeenCalled()
  })

  it("does not expose old captured inbound sidecars as pending when the matching session file vanishes", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)

    const pendingCaptured = makeCatchUpMessage({
      messageGuid: "captured-vanished-session-guid",
      timestamp: Date.parse("2026-04-24T23:20:14.289Z"),
      textForAgent: "captured message with a racy session scan",
    })
    const { recordBlueBubblesInbound } = await import("../../../senses/bluebubbles/inbound-log")
    recordBlueBubblesInbound("testagent", pendingCaptured, "webhook")
    const { sanitizeKey } = await import("../../../heart/config")

    const sessionFilePath = path.join(
      tempAgentRoot,
      "state",
      "sessions",
      "friend-uuid",
      "bluebubbles",
      `${sanitizeKey(pendingCaptured.chat.sessionKey)}.json`,
    )
    fs.mkdirSync(path.dirname(sessionFilePath), { recursive: true })
    fs.symlinkSync(path.join(tempAgentRoot, "missing-session.json"), sessionFilePath)

    const closableServer = createClosableServer()
    mocks.createServer.mockReturnValue(closableServer.server as any)

    const bluebubbles = await import("../../../senses/bluebubbles")
    bluebubbles.startBlueBubblesApp()
    await flushAsyncWork()
    closableServer.close()

    const runtimePath = path.join(tempAgentRoot, "state", "senses", "bluebubbles", "runtime.json")
    await waitFor(() => fs.existsSync(runtimePath))
    expect(JSON.parse(fs.readFileSync(runtimePath, "utf-8"))).toEqual(
      expect.objectContaining({
        upstreamStatus: "ok",
        detail: "upstream reachable",
        pendingRecoveryCount: 0,
      }),
    )
    expect(mocks.repairEvent).not.toHaveBeenCalled()
    expect(mocks.runAgent).not.toHaveBeenCalled()
  })

  it("does not expose actorless pre-v1 sidecars as pending when session activity is inconclusive", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)

    const baseMessage = makeCatchUpMessage({
      messageGuid: "captured-unproven-base-guid",
      timestamp: Date.parse("2026-04-24T23:20:14.289Z"),
      textForAgent: "captured message without superseding proof",
    })
    const { getBlueBubblesInboundLogPath } = await import("../../../senses/bluebubbles/inbound-log")
    const logPath = getBlueBubblesInboundLogPath("testagent", baseMessage.chat.sessionKey)
    fs.mkdirSync(path.dirname(logPath), { recursive: true })
    fs.writeFileSync(
      logPath,
      [
        {
          recordedAt: "2026-04-24T23:20:14.289Z",
          messageGuid: "",
          chatGuid: baseMessage.chat.chatGuid,
          chatIdentifier: baseMessage.chat.chatIdentifier,
          sessionKey: baseMessage.chat.sessionKey,
          textForAgent: "blank guid should remain pending",
          source: "webhook",
        },
        {
          recordedAt: "not-a-date",
          messageGuid: "captured-invalid-recorded-at-guid",
          chatGuid: baseMessage.chat.chatGuid,
          chatIdentifier: baseMessage.chat.chatIdentifier,
          sessionKey: baseMessage.chat.sessionKey,
          textForAgent: "invalid recordedAt should remain pending",
          source: "webhook",
        },
        {
          recordedAt: "2026-04-24T23:20:14.289Z",
          messageGuid: "captured-null-session-guid",
          chatGuid: baseMessage.chat.chatGuid,
          chatIdentifier: baseMessage.chat.chatIdentifier,
          sessionKey: baseMessage.chat.sessionKey,
          textForAgent: "missing session payload should remain pending",
          source: "webhook",
        },
        {
          recordedAt: "2026-04-24T23:20:14.289Z",
          messageGuid: "captured-old-session-activity-guid",
          chatGuid: baseMessage.chat.chatGuid,
          chatIdentifier: baseMessage.chat.chatIdentifier,
          sessionKey: baseMessage.chat.sessionKey,
          textForAgent: "old session activity should remain pending",
          source: "webhook",
        },
      ].map((entry) => JSON.stringify(entry)).join("\n") + "\n",
      "utf-8",
    )
    const { sanitizeKey } = await import("../../../heart/config")
    const nullSessionPath = path.join(
      tempAgentRoot,
      "state",
      "sessions",
      "friend-null",
      "bluebubbles",
      `${sanitizeKey(baseMessage.chat.sessionKey)}.json`,
    )
    const oldActivitySessionPath = path.join(
      tempAgentRoot,
      "state",
      "sessions",
      "friend-old-activity",
      "bluebubbles",
      `${sanitizeKey(baseMessage.chat.sessionKey)}.json`,
    )
    fs.mkdirSync(path.dirname(nullSessionPath), { recursive: true })
    fs.mkdirSync(path.dirname(oldActivitySessionPath), { recursive: true })
    fs.writeFileSync(nullSessionPath, "{}\n", "utf-8")
    fs.writeFileSync(oldActivitySessionPath, "{}\n", "utf-8")
    mocks.loadSession.mockImplementation((filePath: string) => {
      if (filePath === nullSessionPath) return null
      if (filePath !== oldActivitySessionPath) return null
      return {
        messages: [],
        events: [
          {
            role: "system",
            time: { recordedAt: "2026-04-24T23:30:14.289Z" },
          },
          {
            role: "assistant",
          },
          {
            role: "assistant",
            time: { recordedAt: "not-a-date" },
          },
          {
            role: "assistant",
            time: { recordedAt: "2026-04-24T23:10:14.289Z" },
          },
        ],
      } as any
    })

    const closableServer = createClosableServer()
    mocks.createServer.mockReturnValue(closableServer.server as any)

    const bluebubbles = await import("../../../senses/bluebubbles")
    bluebubbles.startBlueBubblesApp()
    await flushAsyncWork()
    closableServer.close()

    const runtimePath = path.join(tempAgentRoot, "state", "senses", "bluebubbles", "runtime.json")
    await waitFor(() => fs.existsSync(runtimePath))
    expect(JSON.parse(fs.readFileSync(runtimePath, "utf-8"))).toEqual(
      expect.objectContaining({
        upstreamStatus: "ok",
        detail: "upstream reachable",
        pendingRecoveryCount: 0,
      }),
    )
    expect(mocks.emitNervesEvent).not.toHaveBeenCalledWith(
      expect.objectContaining({
        event: "senses.bluebubbles_recovery_skip",
        meta: expect.objectContaining({ dedupeReason: "session_superseded" }),
      }),
    )
    expect(mocks.repairEvent).not.toHaveBeenCalled()
    expect(mocks.runAgent).not.toHaveBeenCalled()
  })

  it("keeps overlapping pre-v1 capture and mutation sidecars out of the pending semantic count", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)

    const shared = makeCatchUpMessage({
      messageGuid: "shared-captured-mutation-pending-guid",
      textForAgent: "shared pending recovery should count once",
    })
    const { recordBlueBubblesInbound } = await import("../../../senses/bluebubbles/inbound-log")
    const { recordBlueBubblesMutation } = await import("../../../senses/bluebubbles/mutation-log")
    recordBlueBubblesInbound("testagent", shared, "webhook")
    recordBlueBubblesMutation("testagent", {
      kind: "mutation",
      eventType: "updated-message",
      mutationType: "delivery",
      messageGuid: shared.messageGuid,
      timestamp: shared.timestamp + 1,
      fromMe: false,
      sender: shared.sender,
      chat: shared.chat,
      shouldNotifyAgent: false,
      textForAgent: "message marked as delivered",
      requiresRepair: false,
    })

    const closableServer = createClosableServer()
    mocks.createServer.mockReturnValue(closableServer.server as any)

    const bluebubbles = await import("../../../senses/bluebubbles")
    bluebubbles.startBlueBubblesApp()
    await flushAsyncWork()
    closableServer.close()

    const runtimePath = path.join(tempAgentRoot, "state", "senses", "bluebubbles", "runtime.json")
    await waitFor(() => fs.existsSync(runtimePath))
    expect(JSON.parse(fs.readFileSync(runtimePath, "utf-8"))).toEqual(
      expect.objectContaining({
        upstreamStatus: "ok",
        detail: "upstream reachable",
        pendingRecoveryCount: 0,
      }),
    )
    expect(mocks.repairEvent).not.toHaveBeenCalled()
    expect(mocks.runAgent).not.toHaveBeenCalled()
  })

  it("does not count semantically handled captures as pending regardless of repaired routing", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)

    const handledInbound = await queueStoredSemanticCaptureFromEvent(makeCatchUpMessage({
      messageGuid: "repaired-captured-guid",
      textForAgent: "already recovered captured message",
    }))
    const handledMutation = await queueStoredSemanticCaptureFromEvent(makeCatchUpMessage({
      messageGuid: "repaired-mutation-guid",
      textForAgent: "already recovered mutation message",
    }))
    for (const capture of [handledInbound, handledMutation]) {
      mocks.semanticHandled.set(capture.keyHash, {
        schemaVersion: 1,
        canonicalKey: capture.canonicalKey,
        keyHash: capture.keyHash,
        handledAt: "2026-07-30T18:01:00.000Z",
        outcome: "message_completed",
        detailCode: null,
      })
    }

    const closableServer = createClosableServer()
    mocks.createServer.mockReturnValue(closableServer.server as any)

    const bluebubbles = await import("../../../senses/bluebubbles")
    bluebubbles.startBlueBubblesApp()
    await flushAsyncWork()
    closableServer.close()

    const runtimePath = path.join(tempAgentRoot, "state", "senses", "bluebubbles", "runtime.json")
    await waitFor(() => fs.existsSync(runtimePath)
      && JSON.parse(fs.readFileSync(runtimePath, "utf-8")).detail === "upstream reachable")
    expect(JSON.parse(fs.readFileSync(runtimePath, "utf-8"))).toEqual(
      expect.objectContaining({
        upstreamStatus: "ok",
        detail: "upstream reachable",
        pendingRecoveryCount: 0,
      }),
    )
    expect(mocks.repairEvent).not.toHaveBeenCalled()
    expect(mocks.runAgent).not.toHaveBeenCalled()
  })

  it("keeps runtime healthy when catch-up discovery fails without pending recovery", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    mocks.listRecentMessages.mockRejectedValueOnce("catch-up listing failed")

    const closableServer = createClosableServer()
    mocks.createServer.mockReturnValue(closableServer.server as any)

    const bluebubbles = await import("../../../senses/bluebubbles")
    bluebubbles.startBlueBubblesApp()
    await flushAsyncWork()
    closableServer.close()

    const runtimePath = path.join(tempAgentRoot, "state", "senses", "bluebubbles", "runtime.json")
    await waitFor(() => fs.existsSync(runtimePath))
    expect(JSON.parse(fs.readFileSync(runtimePath, "utf-8"))).toEqual(
      expect.objectContaining({
        upstreamStatus: "ok",
        detail: "1 message(s) unrecoverable this cycle; upstream ok",
        pendingRecoveryCount: 0,
      }),
    )
  })

  it("writes runtime error state when the BlueBubbles upstream health probe fails before backlog recovery", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)

    await queueStoredSemanticCapture({
      ...dmTopLevelPayload,
      data: { ...dmTopLevelPayload.data, guid: "unhealthy-message-guid", text: "pending while unhealthy" },
    })
    mocks.checkHealth.mockRejectedValueOnce(new Error("upstream unreachable"))

    const closableServer = createClosableServer()
    mocks.createServer.mockReturnValue(closableServer.server as any)

    const bluebubbles = await import("../../../senses/bluebubbles")
    bluebubbles.startBlueBubblesApp()
    await flushAsyncWork()
    closableServer.close()

    const runtimePath = path.join(tempAgentRoot, "state", "senses", "bluebubbles", "runtime.json")
    await waitFor(() => fs.existsSync(runtimePath))
    expect(JSON.parse(fs.readFileSync(runtimePath, "utf-8"))).toEqual(
      expect.objectContaining({
        upstreamStatus: "error",
        detail: "upstream unreachable",
        pendingRecoveryCount: 1,
      }),
    )
  })

  it("settles a trust-gated message with a semantic handled receipt after its audit sidecar", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)

    mocks.handleInboundTurn.mockResolvedValueOnce({
      gateResult: {
        allowed: false,
        autoReply: "Please reach me in our group chat instead.",
      },
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)

    expect(result).toEqual({
      handled: true,
      notifiedAgent: true,
      kind: "message",
    })

    const { hasRecordedBlueBubblesInbound } = await import("../../../senses/bluebubbles/inbound-log")
    expect(hasRecordedBlueBubblesInbound("testagent", "chat:any;-;owner@example.test", "B20D4E2B-2E6E-48B5-95CD-6E24A368E4A7")).toBe(true)
    const { hasProcessedBlueBubblesMessage } = await import("../../../senses/bluebubbles/processed-log")
    expect(hasProcessedBlueBubblesMessage("testagent", "chat:any;-;owner@example.test", "B20D4E2B-2E6E-48B5-95CD-6E24A368E4A7")).toBe(true)
    const capture = mocks.writeSemanticCapture.mock.calls[0]?.[1]
    expect(mocks.writeSemanticHandled).toHaveBeenCalledWith(
      "testagent",
      expect.objectContaining({ keyHash: capture.keyHash, outcome: "message_completed" }),
    )
  })

  it("writes only one inbound sidecar entry per handled message turn", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)

    mocks.handleInboundTurn.mockResolvedValueOnce({
      gateResult: {
        allowed: true,
      },
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)

    expect(result).toEqual({
      handled: true,
      notifiedAgent: false,
      kind: "message",
      reason: "no_visible_reply",
    })

    const { getBlueBubblesInboundLogPath } = await import("../../../senses/bluebubbles/inbound-log")
    const logPath = getBlueBubblesInboundLogPath("testagent", "chat:any;-;owner@example.test")
    const lines = fs.readFileSync(logPath, "utf-8").trim().split("\n")

    expect(lines).toHaveLength(1)
    expect(JSON.parse(lines[0] ?? "{}")).toEqual(
      expect.objectContaining({
        messageGuid: "B20D4E2B-2E6E-48B5-95CD-6E24A368E4A7",
        source: "webhook",
      }),
    )
  })

  it("settles an edit capture as a completed turn", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    const bluebubbles = await import("../../../senses/bluebubbles")

    const result = await bluebubbles.handleBlueBubblesEvent(editPayload)

    expect(result).toEqual(expect.objectContaining({ handled: true, notifiedAgent: true }))
    expect(mocks.handleInboundTurn).toHaveBeenCalledTimes(1)
    expect(mocks.writeSemanticHandled).toHaveBeenCalledWith(
      "testagent",
      expect.objectContaining({ outcome: "message_completed" }),
    )
  })

  it("does not let a legacy processed sidecar suppress a newly captured v1 semantic message", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)

    const { recordProcessedBlueBubblesMessage } = await import("../../../senses/bluebubbles/processed-log")
    recordProcessedBlueBubblesMessage("testagent", {
      kind: "message",
      eventType: "new-message",
      messageGuid: "B20D4E2B-2E6E-48B5-95CD-6E24A368E4A7",
      timestamp: Date.parse("2026-03-11T18:19:00.000Z"),
      fromMe: false,
      sender: {
        provider: "imessage-handle",
        externalId: "owner@example.test",
        rawId: "owner@example.test",
        displayName: "owner@example.test",
      },
      chat: {
        chatGuid: "any;-;owner@example.test",
        chatIdentifier: "owner@example.test",
        isGroup: false,
        sessionKey: "chat:any;-;owner@example.test",
        sendTarget: { kind: "chat_guid", value: "any;-;owner@example.test" },
        participantHandles: [],
      },
      text: "top-level follow-up",
      textForAgent: "top-level follow-up",
      attachments: [],
      hasPayloadData: false,
      requiresRepair: false,
    }, "webhook", "turn-complete")

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)

    expect(result).toEqual(expect.objectContaining({
      handled: true,
      notifiedAgent: true,
      kind: "message",
    }))
    expect(mocks.handleInboundTurn).toHaveBeenCalledTimes(1)
    expect(mocks.writeSemanticHandled).toHaveBeenCalledTimes(1)
  })

  // Regression guard for the double-VLM bug observed live on 2026-04-08T00:58Z:
  // BlueBubbles sent a `new-message` webhook for an image-bearing iMessage,
  // slugger ran the full repair → hydrate → VLM describe path, then ~3s later
  // BB sent an `updated-message` webhook for the SAME messageGuid (delivery/
  // read status update). The BB sense's `repairEvent` path promotes
  // updated-message events with recoverable content back to `message` kind,
  // which re-ran hydrateBlueBubblesAttachments and issued a SECOND VLM
  // describe call for the same 291KB attachment — ~14s extra latency and
  // double the MiniMax VLM token spend, for a turn that was going to be
  // deduped downstream anyway. See `handleBlueBubblesEvent` in index.ts for
  // the pre-repair dedup.
  it("skips repairEvent entirely when an updated-message semantic identity is already handled (no duplicate VLM describe)", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)

    const capture = await makeStoredSemanticCapture(editPayload)
    mocks.semanticCaptures.set(capture.keyHash, capture)
    mocks.semanticHandled.set(capture.keyHash, {
      schemaVersion: 1,
      canonicalKey: capture.canonicalKey,
      keyHash: capture.keyHash,
      handledAt: "2026-07-30T18:01:00.000Z",
      outcome: "edit_capture_only",
      detailCode: null,
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.handleBlueBubblesEvent(editPayload)

    expect(mocks.acquireSemanticClaim).toHaveBeenCalledWith(
      "testagent",
      expect.objectContaining({ canonicalKey: capture.canonicalKey, keyHash: capture.keyHash }),
    )
    expect(mocks.repairEvent).not.toHaveBeenCalled()
    expect(result.handled).toBe(true)
  })

  it("fences an older same-chat turn while a newer observation is still being repaired", async () => {
    const releaseFirstRepair = createDeferred<void>()
    const releaseSecondRepair = createDeferred<void>()
    let repairCount = 0
    mocks.repairEvent.mockImplementation(async (event: unknown) => {
      const invocation = ++repairCount
      if (invocation === 1) await releaseFirstRepair.promise
      if (invocation === 2) await releaseSecondRepair.promise
      return event
    })
    const firstPayload = {
      ...dmTopLevelPayload,
      data: {
        ...dmTopLevelPayload.data,
        guid: "SAME-CHAT-OLDER",
        text: "older turn",
      },
    }
    const secondPayload = {
      ...dmTopLevelPayload,
      data: {
        ...dmTopLevelPayload.data,
        guid: "SAME-CHAT-NEWER",
        text: "newer turn",
      },
    }
    const bluebubbles = await import("../../../senses/bluebubbles")

    const first = bluebubbles.handleBlueBubblesEvent(firstPayload)
    await waitFor(() => repairCount === 1)
    const second = bluebubbles.handleBlueBubblesEvent(secondPayload)
    await waitFor(() => repairCount === 2)

    releaseFirstRepair.resolve()
    await waitFor(() => mocks.emitNervesEvent.mock.calls.filter(
      ([event]) => event.event === "senses.bluebubbles_latest_turn_promoted",
    ).length === 1)
    expect(mocks.handleInboundTurn).not.toHaveBeenCalled()

    releaseSecondRepair.resolve()
    const [firstResult, secondResult] = await Promise.all([first, second])

    expect(firstResult).toEqual(expect.objectContaining({
      handled: true,
      notifiedAgent: false,
      reason: "superseded",
    }))
    expect(secondResult).toEqual(expect.objectContaining({
      handled: true,
      notifiedAgent: true,
    }))
    expect(mocks.handleInboundTurn).toHaveBeenCalledTimes(1)
    expect(mocks.writeSemanticHandled).toHaveBeenCalledWith(
      "testagent",
      expect.objectContaining({ outcome: "message_observed" }),
    )
    expect(mocks.writeSemanticHandled).toHaveBeenCalledWith(
      "testagent",
      expect.objectContaining({ outcome: "message_completed" }),
    )
  })

  it("reserves canonical ordering before friend resolution, then persists the older inbound before yielding", async () => {
    const firstFriend = createDeferred<any>()
    mocks.resolveContext
      .mockImplementationOnce(() => firstFriend.promise)
      .mockResolvedValueOnce(defaultFriendContext)
    const firstPayload = {
      ...dmTopLevelPayload,
      data: { ...dmTopLevelPayload.data, guid: "PRELOCK-OLDER", text: "older before lock" },
    }
    const secondPayload = {
      ...dmTopLevelPayload,
      data: { ...dmTopLevelPayload.data, guid: "PRELOCK-NEWER", text: "newer before lock" },
    }
    const bluebubbles = await import("../../../senses/bluebubbles")

    const first = bluebubbles.handleBlueBubblesEvent(firstPayload)
    await waitFor(() => mocks.resolveContext.mock.calls.length === 1)
    const second = bluebubbles.handleBlueBubblesEvent(secondPayload)
    await flushAsyncWork()
    expect(mocks.resolveContext).toHaveBeenCalledTimes(1)
    expect(mocks.handleInboundTurn).not.toHaveBeenCalled()
    firstFriend.resolve(defaultFriendContext)

    const [firstResult, secondResult] = await Promise.all([first, second])

    expect(firstResult).toEqual(expect.objectContaining({ reason: "superseded", notifiedAgent: false }))
    expect(secondResult).toEqual(expect.objectContaining({ notifiedAgent: true }))
    expect(mocks.saveSession.mock.calls[0]?.[1]).toEqual(expect.arrayContaining([
      expect.objectContaining({ role: "user", content: "older before lock" }),
    ]))
    expect(mocks.handleInboundTurn).toHaveBeenCalledTimes(1)
  })

  it("rechecks ownership after reply-context fetch and before constructing callbacks", async () => {
    const firstReplyContext = createDeferred<string | null>()
    const getMessageText = vi.fn()
      .mockImplementationOnce(() => firstReplyContext.promise)
      .mockResolvedValueOnce(null)
    const client = {
      sendText: mocks.sendText,
      editMessage: mocks.editMessage,
      setTyping: mocks.setTyping,
      markChatRead: mocks.markChatRead,
      checkHealth: mocks.checkHealth,
      listRecentMessages: mocks.listRecentMessages,
      repairEvent: mocks.repairEvent,
      getMessageText,
    }
    const firstPayload = {
      ...dmThreadPayload,
      data: { ...dmThreadPayload.data, guid: "ORIENTATION-OLDER", text: "older orientation" },
    }
    const secondPayload = {
      ...dmThreadPayload,
      data: { ...dmThreadPayload.data, guid: "ORIENTATION-NEWER", text: "newer orientation" },
    }
    const bluebubbles = await import("../../../senses/bluebubbles")

    const first = bluebubbles.handleBlueBubblesEvent(firstPayload, { createClient: () => client as any })
    await waitFor(() => getMessageText.mock.calls.length === 1, 4_000)
    const second = bluebubbles.handleBlueBubblesEvent(secondPayload, { createClient: () => client as any })
    await waitFor(() => mocks.repairEvent.mock.calls.length === 2)
    await flushAsyncWork()
    firstReplyContext.resolve("older reply context")

    const [firstResult, secondResult] = await Promise.all([first, second])

    expect(firstResult).toEqual(expect.objectContaining({ reason: "superseded", notifiedAgent: false }))
    expect(secondResult).toEqual(expect.objectContaining({ notifiedAgent: true }))
    expect(mocks.handleInboundTurn).toHaveBeenCalledTimes(1)
  })

  it("continues with explicitly unknown reply context when the lookup fails", async () => {
    mocks.getMessageText.mockRejectedValueOnce(new Error("reply lookup unavailable"))
    const bluebubbles = await import("../../../senses/bluebubbles")

    const result = await bluebubbles.handleBlueBubblesEvent(dmThreadPayload)

    expect(result).toEqual(expect.objectContaining({ notifiedAgent: true }))
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_reply_context",
      message: "could not fetch replied-to message text",
      meta: expect.objectContaining({ hasText: false }),
    }))
  })

  it("keeps an older unsend capture-only when recovery took the chat for a newer message while it waited", async () => {
    const claim = createDeferred<void>()
    const defaultAcquire = mocks.acquireSemanticClaim.getMockImplementation()!
    mocks.acquireSemanticClaim.mockImplementationOnce(async (...args: any[]) => {
      await claim.promise
      return defaultAcquire(...args)
    })
    const chat = { chatGuid: unsendPayload.data.chats[0].guid, chatIdentifier: unsendPayload.data.chats[0].chatIdentifier }
    const bluebubbles = await import("../../../senses/bluebubbles")
    const latestTurns = await import("../../../senses/bluebubbles/latest-turn")

    const older = bluebubbles.handleBlueBubblesEvent(unsendPayload)
    await waitFor(() => mocks.acquireSemanticClaim.mock.calls.length === 1)
    const newer = latestTurns.reserveObservation(chat)
    const promotion = latestTurns.promote(newer, chat)
    if (promotion.status !== "promoted") throw new Error("expected the newer message to take the chat")
    claim.resolve()

    await expect(older).resolves.toEqual(expect.objectContaining({ notifiedAgent: false, reason: "mutation_state_only" }))
    expect(latestTurns.isCurrent(promotion.capability)).toBe(true)
    latestTurns.finish(promotion.capability)
  })

  it("keeps an unsend capture-only when only an address no chat is known by routes it", async () => {
    const unrouted = {
      ...unsendPayload,
      data: {
        ...unsendPayload.data,
        guid: "UNROUTED-UNSEND",
        chats: [{ ...unsendPayload.data.chats[0], guid: "", chatIdentifier: "nobody-yet@example.test" }],
      },
    }
    const bluebubbles = await import("../../../senses/bluebubbles")

    await expect(bluebubbles.handleBlueBubblesEvent(unrouted)).resolves.toEqual(expect.objectContaining({
      notifiedAgent: false,
      reason: "mutation_state_only",
    }))
    expect(mocks.runAgent).not.toHaveBeenCalled()
  })

  it("keeps an older unsend capture-only when a newer same-chat turn already owns the lane", async () => {
    const firstClaim = createDeferred<void>()
    const defaultAcquire = mocks.acquireSemanticClaim.getMockImplementation()!
    mocks.acquireSemanticClaim.mockImplementationOnce(async (...args: any[]) => {
      await firstClaim.promise
      return defaultAcquire(...args)
    })
    const olderUnsend = { ...unsendPayload, data: { ...unsendPayload.data, guid: "STALE-UNSEND" } }
    const newerMessage = {
      ...dmTopLevelPayload,
      data: { ...dmTopLevelPayload.data, guid: "NEWER-AFTER-UNSEND", text: "newer after unsend" },
    }
    const bluebubbles = await import("../../../senses/bluebubbles")

    const first = bluebubbles.handleBlueBubblesEvent(olderUnsend)
    await waitFor(() => mocks.acquireSemanticClaim.mock.calls.length === 1)
    // The newer message waits for the older arrival to take its place in the chat first.
    const second = bluebubbles.handleBlueBubblesEvent(newerMessage)
    await waitFor(() => mocks.emitNervesEvent.mock.calls.some(([event]: any[]) => event?.event === "senses.bluebubbles_older_observation_wait"))
    firstClaim.resolve()
    const secondResult = await second

    expect(await first).toEqual(expect.objectContaining({ reason: "mutation_state_only", notifiedAgent: false }))
    expect(secondResult).toEqual(expect.objectContaining({ notifiedAgent: true }))
    expect(mocks.writeSemanticHandled).toHaveBeenCalledWith(
      "testagent",
      expect.objectContaining({ outcome: "unsend_capture_only" }),
    )
  })

  it("settles an older edit as superseded when a newer same-chat turn already owns the lane", async () => {
    const firstClaim = createDeferred<void>()
    const defaultAcquire = mocks.acquireSemanticClaim.getMockImplementation()!
    mocks.acquireSemanticClaim.mockImplementationOnce(async (...args: any[]) => {
      await firstClaim.promise
      return defaultAcquire(...args)
    })
    const olderEdit = {
      ...editPayload,
      data: { ...editPayload.data, guid: "STALE-CAPTURE-ONLY-EDIT" },
    }
    const newerMessage = {
      ...dmTopLevelPayload,
      data: { ...dmTopLevelPayload.data, guid: "NEWER-AFTER-EDIT", text: "newer after edit" },
    }
    const bluebubbles = await import("../../../senses/bluebubbles")

    const first = bluebubbles.handleBlueBubblesEvent(olderEdit)
    await waitFor(() => mocks.acquireSemanticClaim.mock.calls.length === 1)
    // The newer message waits for the older arrival to take its place in the chat first, then supersedes its turn.
    const second = bluebubbles.handleBlueBubblesEvent(newerMessage)
    await waitFor(() => mocks.emitNervesEvent.mock.calls.some(([event]: any[]) => event?.event === "senses.bluebubbles_older_observation_wait"))
    firstClaim.resolve()
    const [firstResult, secondResult] = await Promise.all([first, second])

    expect(firstResult).toEqual(expect.objectContaining({
      reason: "superseded",
      notifiedAgent: false,
    }))
    expect(secondResult).toEqual(expect.objectContaining({ notifiedAgent: true }))
    expect(mocks.writeSemanticHandled).toHaveBeenCalledWith(
      "testagent",
      expect.objectContaining({ outcome: "message_observed" }),
    )
  })

  it("lets an arriving reaction supersede an in-flight message and hands the reaction to the agent", async () => {
    const releaseMessageModel = createDeferred<void>()
    mocks.runAgent.mockImplementationOnce(async (_messages, callbacks) => {
      callbacks.onModelStart()
      callbacks.onTextChunk("stale answer to the message")
      await releaseMessageModel.promise
      return {
        outcome: "settled",
        completion: { answer: "stale answer to the message", intent: "complete" },
        usage: {
          input_tokens: 10,
          output_tokens: 5,
          reasoning_tokens: 0,
          total_tokens: 15,
        },
      }
    })
    const message = {
      ...dmTopLevelPayload,
      data: {
        ...dmTopLevelPayload.data,
        guid: "MESSAGE-BEFORE-REACTION",
        text: "please stop the RSVP habit",
      },
    }
    const reaction = {
      ...reactionPayload,
      data: {
        ...reactionPayload.data,
        guid: "REACTION-AFTER-MESSAGE",
      },
    }
    const bluebubbles = await import("../../../senses/bluebubbles")

    const messageHandling = bluebubbles.handleBlueBubblesEvent(message)
    await waitFor(() => mocks.runAgent.mock.calls.length === 1)
    const reactionHandling = bluebubbles.handleBlueBubblesEvent(reaction)
    releaseMessageModel.resolve()
    const [reactionResult, messageResult] = await Promise.all([reactionHandling, messageHandling])

    expect(messageResult).toEqual(expect.objectContaining({
      kind: "message",
      notifiedAgent: false,
      reason: "superseded",
    }))
    expect(reactionResult).toEqual(expect.objectContaining({ notifiedAgent: true }))
    expect(mocks.runAgent).toHaveBeenCalledTimes(2)
    expect(mocks.runAgent.mock.calls[1]?.[4]).toEqual(expect.objectContaining({ isReactionSignal: true }))
    expect(mocks.sendText.mock.calls.map((call: any[]) => call[0]?.text)).not.toContain("stale answer to the message")
  })

  it("settles an older message as superseded when a newer same-chat turn already owns the lane", async () => {
    const firstClaim = createDeferred<void>()
    const defaultAcquire = mocks.acquireSemanticClaim.getMockImplementation()!
    mocks.acquireSemanticClaim.mockImplementationOnce(async (...args: any[]) => {
      await firstClaim.promise
      return defaultAcquire(...args)
    })
    const olderMessage = {
      ...dmTopLevelPayload,
      data: { ...dmTopLevelPayload.data, guid: "STALE-OLDER-MESSAGE", text: "stale older message" },
    }
    const newerMessage = {
      ...dmTopLevelPayload,
      data: { ...dmTopLevelPayload.data, guid: "STALE-NEWER-MESSAGE", text: "stale newer message" },
    }
    const bluebubbles = await import("../../../senses/bluebubbles")

    const first = bluebubbles.handleBlueBubblesEvent(olderMessage)
    await waitFor(() => mocks.acquireSemanticClaim.mock.calls.length === 1)
    // The newer message waits for the older arrival to take its place in the chat first, then supersedes its turn.
    const second = bluebubbles.handleBlueBubblesEvent(newerMessage)
    await waitFor(() => mocks.emitNervesEvent.mock.calls.some(([event]: any[]) => event?.event === "senses.bluebubbles_older_observation_wait"))
    firstClaim.resolve()
    const [firstResult, secondResult] = await Promise.all([first, second])

    expect(firstResult).toEqual(expect.objectContaining({ reason: "superseded", notifiedAgent: false }))
    expect(secondResult).toEqual(expect.objectContaining({ notifiedAgent: true }))
    expect(mocks.writeSemanticHandled).toHaveBeenCalledWith(
      "testagent",
      expect.objectContaining({ outcome: "message_observed" }),
    )
  })

  it("canonicalizes a GUID-only chat without inventing an identifier", async () => {
    const payload = {
      ...dmTopLevelPayload,
      data: {
        ...dmTopLevelPayload.data,
        guid: "GUID-ONLY-MESSAGE",
        text: "opaque guid only",
        chats: [{ guid: "opaque-chat-guid", style: 45 }],
      },
    }
    const bluebubbles = await import("../../../senses/bluebubbles")

    await bluebubbles.handleBlueBubblesEvent(payload)

    expect(mocks.sendText).toHaveBeenCalledWith(expect.objectContaining({
      chat: expect.objectContaining({
        chatGuid: "opaque-chat-guid",
        sessionKey: "chat:opaque-chat-guid",
      }),
    }))
    expect(mocks.sendText.mock.calls[0]?.[0]?.chat).not.toHaveProperty("chatIdentifier")
  })

  it("does not run the same webhook message guid through the pipeline twice when deliveries race", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)

    const releaseFirst = createDeferred<void>()
    let invocationCount = 0

    mocks.handleInboundTurn.mockImplementation(async () => {
      invocationCount += 1
      if (invocationCount === 1) {
        await releaseFirst.promise
      }
      return {
        gateResult: { allowed: true },
      }
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const first = bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)
    await waitFor(() => invocationCount === 1)

    const second = bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)
    await flushAsyncWork()

    expect(invocationCount).toBe(1)

    releaseFirst.resolve()
    const results = await Promise.all([first, second])

    expect(invocationCount).toBe(1)
    expect(results.some((result) => result.reason === "already_processed")).toBe(true)
    expect(mocks.writeSemanticCapture).toHaveBeenCalledTimes(2)
    expect(mocks.acquireSemanticClaim).toHaveBeenCalledTimes(1)
    expect(mocks.writeSemanticHandled).toHaveBeenCalledTimes(1)
  })

  it("does not repair the same webhook message guid twice when duplicate deliveries race before hydrate finishes", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)

    const releaseRepair = createDeferred<void>()
    let repairCount = 0
    mocks.repairEvent.mockImplementation(async (event: unknown) => {
      repairCount += 1
      if (repairCount === 1) {
        await releaseRepair.promise
      }
      return event
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const first = bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)
    await waitFor(() => repairCount === 1)

    const second = bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)
    await flushAsyncWork()

    expect(repairCount).toBe(1)
    expect(mocks.handleInboundTurn).not.toHaveBeenCalled()

    releaseRepair.resolve()
    const results = await Promise.all([first, second])

    expect(repairCount).toBe(1)
    expect(mocks.handleInboundTurn).toHaveBeenCalledTimes(1)
    expect(results.some((result) => result.reason === "already_processed")).toBe(true)
    expect(mocks.writeSemanticCapture).toHaveBeenCalledTimes(2)
    expect(mocks.acquireSemanticClaim).toHaveBeenCalledTimes(1)
    expect(mocks.writeSemanticHandled).toHaveBeenCalledTimes(1)
  })

  it("does not let a legacy processed row appearing during repair become semantic authority", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)

    const { normalizeBlueBubblesEvent } = await import("../../../senses/bluebubbles/model")
    const normalized = normalizeBlueBubblesEvent(dmTopLevelPayload)
    const { recordProcessedBlueBubblesMessage } = await import("../../../senses/bluebubbles/processed-log")

    mocks.repairEvent.mockImplementationOnce(async (event: unknown) => {
      recordProcessedBlueBubblesMessage("testagent", normalized, "webhook", "turn-complete")
      return event
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)

    expect(result).toEqual(expect.objectContaining({
      handled: true,
      notifiedAgent: true,
      kind: "message",
    }))
    expect(mocks.handleInboundTurn).toHaveBeenCalledTimes(1)
    expect(mocks.writeSemanticHandled).toHaveBeenCalledTimes(1)
    expect(mocks.releaseSemanticClaim).toHaveBeenCalledTimes(1)
  })

  it("recovers captured-but-unhandled v1 semantic messages", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    const capture = await makeStoredSemanticCapture({
      ...dmTopLevelPayload,
      data: {
        ...dmTopLevelPayload.data,
        guid: "captured-recovery-guid",
        text: "captured recovery",
      },
    })
    mocks.listPendingSemanticCaptures.mockReturnValue([capture])

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.recoverCapturedBlueBubblesInboundMessages()

    expect(result).toEqual({ recovered: 1, skipped: 0, failed: 0 })
    expect(mocks.runAgent).toHaveBeenCalledTimes(1)
    expect(mocks.writeSemanticHandled).toHaveBeenCalledWith(
      "testagent",
      expect.objectContaining({ keyHash: capture.keyHash, outcome: "message_completed" }),
    )
  })

  it("runs queued captured recovery shortly after startup without running inside runtime sync", async () => {
    vi.useFakeTimers()
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)

    const capture = await queueStoredSemanticCapture({
      ...dmTopLevelPayload,
      data: {
        ...dmTopLevelPayload.data,
        guid: "delayed-captured-recovery-guid",
        text: "delayed captured recovery",
        dateCreated: Date.parse("2026-04-24T23:20:14.289Z"),
      },
    })

    const closableServer = createClosableServer()
    mocks.createServer.mockReturnValue(closableServer.server as any)

    const bluebubbles = await import("../../../senses/bluebubbles")
    bluebubbles.startBlueBubblesApp()
    await flushAsyncWork()
    expect(mocks.repairEvent).not.toHaveBeenCalled()
    expect(mocks.runAgent).not.toHaveBeenCalled()

    await vi.advanceTimersByTimeAsync(999)
    expect(mocks.repairEvent).not.toHaveBeenCalled()
    expect(mocks.runAgent).not.toHaveBeenCalled()

    await vi.advanceTimersByTimeAsync(1)
    await flushAsyncWork()

    expect(mocks.repairEvent).toHaveBeenCalledTimes(1)
    expect(mocks.runAgent).toHaveBeenCalledTimes(1)
    expect(mocks.semanticHandled.get(capture.keyHash)).toEqual(expect.objectContaining({
      keyHash: capture.keyHash,
      outcome: "message_completed",
    }))

    const runtimePath = path.join(tempAgentRoot, "state", "senses", "bluebubbles", "runtime.json")
    expect(JSON.parse(fs.readFileSync(runtimePath, "utf-8"))).toEqual(
      expect.objectContaining({
        upstreamStatus: "ok",
        detail: "upstream reachable",
        pendingRecoveryCount: 0,
      }),
    )
    closableServer.close()
  })

  it("seeds persisted startup captures before accepting a newer live webhook", async () => {
    vi.useFakeTimers()
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    await queueStoredSemanticCapture({
      ...dmTopLevelPayload,
      data: {
        ...dmTopLevelPayload.data,
        guid: "PERSISTED-BEFORE-RESTART",
        text: "older persisted message",
      },
    }, { capturedAt: "2026-08-13T10:00:00.000Z" })

    const closableServer = createClosableServer()
    let handler: ((req: any, res: any) => Promise<void>) | undefined
    mocks.createServer.mockImplementation((candidate: any) => {
      handler = candidate
      return closableServer.server
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    bluebubbles.startBlueBubblesApp()
    if (!handler) throw new Error("expected webhook handler")
    const livePayload = {
      ...dmTopLevelPayload,
      data: {
        ...dmTopLevelPayload.data,
        guid: "LIVE-AFTER-RESTART",
        text: "newer live message",
      },
    }
    const response = createMockResponse()
    await handler(
      createMockRequest("POST", "/bluebubbles-webhook?password=secret-token", livePayload),
      response.res,
    )
    await response.done
    await vi.advanceTimersByTimeAsync(0)
    await flushAsyncWork()
    expect(mocks.sendText).toHaveBeenCalledTimes(1)

    const recovery = await bluebubbles.recoverCapturedBlueBubblesInboundMessages()
    expect(recovery).toEqual(expect.objectContaining({ recovered: 0, failed: 0 }))
    expect(mocks.sendText).toHaveBeenCalledTimes(1)
    expect(mocks.sendText).toHaveBeenCalledWith(expect.objectContaining({ text: "got it" }))
    closableServer.close()
  })

  it("does not seed audit-only or unroutable startup captures as turn fences", async () => {
    const auditCapture = await makeStoredSemanticCapture(readPayload)
    const invalidBase = await makeStoredSemanticCapture(dmTopLevelPayload)
    const invalidCapture = {
      ...invalidBase,
      event: {
        ...invalidBase.event,
        eventGuid: null,
      },
    }
    mocks.listPendingSemanticCaptures.mockReturnValue([
      auditCapture,
      invalidCapture,
    ])

    const bluebubbles = await import("../../../senses/bluebubbles")

    expect(bluebubbles.seedBlueBubblesStartupSemanticObservations()).toBe(0)
  })

  it("reserves the initial upstream catch-up epoch before accepting live webhooks", async () => {
    vi.useFakeTimers()
    vi.setSystemTime(new Date("2026-08-13T12:00:00.000Z"))
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    const startupHealth = createDeferred<void>()
    mocks.checkHealth.mockImplementationOnce(() => startupHealth.promise)
    const missedBeforeRestart = makeCatchUpMessage({
      messageGuid: "MISSED-BEFORE-RESTART",
      timestamp: Date.now() - 60_000,
      textForAgent: "older upstream message",
    })
    mocks.listRecentMessages.mockImplementation(async (params: any = {}) => (
      typeof params.beforeTimestamp === "number"
        && params.beforeTimestamp >= missedBeforeRestart.timestamp
        ? [missedBeforeRestart]
        : []
    ))

    const closableServer = createClosableServer()
    let handler: ((req: any, res: any) => Promise<void>) | undefined
    mocks.createServer.mockImplementation((candidate: any) => {
      handler = candidate
      return closableServer.server
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    bluebubbles.startBlueBubblesApp()
    if (!handler) throw new Error("expected webhook handler")
    const response = createMockResponse()
    await handler(
      createMockRequest("POST", "/bluebubbles-webhook?password=secret-token", {
        ...dmTopLevelPayload,
        data: {
          ...dmTopLevelPayload.data,
          guid: "LIVE-WHILE-STARTUP-HEALTH-PENDING",
          text: "newer live while startup sync is pending",
        },
      }),
      response.res,
    )
    await response.done
    await vi.advanceTimersByTimeAsync(0)
    await flushAsyncWork()
    expect(mocks.sendText).toHaveBeenCalledTimes(1)

    startupHealth.resolve()
    await vi.advanceTimersByTimeAsync(0)
    await flushAsyncWork()
    expect(mocks.writeSemanticCapture.mock.calls.some((call: unknown[]) => (
      call[1]?.event?.eventGuid === "MISSED-BEFORE-RESTART"
    ))).toBe(true)
    const recovery = await bluebubbles.recoverCapturedBlueBubblesInboundMessages()
    expect(recovery).toEqual(expect.objectContaining({ recovered: 0, failed: 0 }))
    expect(mocks.sendText).toHaveBeenCalledTimes(1)
    closableServer.close()
  })

  it("keeps guidless pre-v1 captured sidecars audit-only instead of fabricating event identity", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)

    const { getBlueBubblesInboundLogPath } = await import("../../../senses/bluebubbles/inbound-log")
    const logPath = getBlueBubblesInboundLogPath("testagent", "chat:any;-;owner@example.test")
    fs.mkdirSync(path.dirname(logPath), { recursive: true })
    fs.writeFileSync(
      logPath,
      `${JSON.stringify({
        recordedAt: "2026-04-24T23:20:14.289Z",
        messageGuid: "   ",
        chatGuid: "any;-;owner@example.test",
        chatIdentifier: "owner@example.test",
        sessionKey: "chat:any;-;owner@example.test",
        textForAgent: "captured recovery without a guid",
        source: "webhook",
      })}\n`,
      "utf-8",
    )
    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.recoverCapturedBlueBubblesInboundMessages()

    expect(result).toEqual({ recovered: 0, skipped: 1, failed: 0 })
    expect(mocks.repairEvent).not.toHaveBeenCalled()
    expect(mocks.runAgent).not.toHaveBeenCalled()
    expect(mocks.acquireSemanticClaim).not.toHaveBeenCalled()
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_legacy_recovery_blocked",
      meta: expect.objectContaining({ actorPresent: false }),
    }))
  })

  it("processes the newest captured observation first and settles older same-chat work", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)

    const newer = await makeStoredSemanticCapture({
      ...dmTopLevelPayload,
      data: {
        ...dmTopLevelPayload.data,
        guid: "captured-newer-guid",
        text: "newer captured message",
      },
    }, { capturedAt: "2026-07-30T18:01:00.000Z" })
    const older = await makeStoredSemanticCapture({
      ...dmTopLevelPayload,
      data: {
        ...dmTopLevelPayload.data,
        guid: "captured-older-guid",
        text: "older captured message",
      },
    }, { capturedAt: "2026-07-30T18:00:00.000Z" })
    mocks.listPendingSemanticCaptures.mockReturnValue([newer, older])

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.recoverCapturedBlueBubblesInboundMessages()

    expect(result).toEqual({ recovered: 1, skipped: 1, failed: 0 })
    expect(mocks.repairEvent.mock.calls[0]?.[0]).toEqual(expect.objectContaining({
      messageGuid: "captured-newer-guid",
    }))
    expect(mocks.repairEvent.mock.calls[1]?.[0]).toEqual(expect.objectContaining({
      messageGuid: "captured-older-guid",
    }))
    expect(mocks.sendText).toHaveBeenCalledTimes(1)
  })

  it("recovers seeded same-chat messages listed out of order without the newer turn waiting on the older", async () => {
    const capturedAt = "2026-08-13T10:00:00.000Z"
    const observationEpoch = "2026-08-13T09:59:59.000Z/44444444-4444-4444-8444-444444444444"
    const older = {
      ...await makeStoredSemanticCapture({
        ...dmTopLevelPayload,
        data: { ...dmTopLevelPayload.data, guid: "SEEDED-OLDER-MESSAGE", text: "first thought" },
      }, { capturedAt }),
      observationEpoch,
      observationOrdinal: 7,
    }
    const newer = {
      ...await makeStoredSemanticCapture({
        ...dmTopLevelPayload,
        data: { ...dmTopLevelPayload.data, guid: "SEEDED-NEWER-MESSAGE", text: "second thought" },
      }, { capturedAt }),
      observationEpoch,
      observationOrdinal: 8,
    }
    mocks.listPendingSemanticCaptures.mockReturnValue([newer, older])

    const bluebubbles = await import("../../../senses/bluebubbles")
    expect(bluebubbles.seedBlueBubblesStartupSemanticObservations()).toBe(2)
    const result = await bluebubbles.recoverCapturedBlueBubblesInboundMessages()

    expect(result).toEqual({ recovered: 1, skipped: 1, failed: 0 })
    expect(mocks.runAgent).toHaveBeenCalledTimes(1)
    expect(JSON.stringify(firstRunAgentMessages())).toContain("second thought")
  }, 20_000)

  it("restores same-millisecond message then reaction order from durable observation ordinals", async () => {
    const capturedAt = "2026-08-13T10:00:00.000Z"
    const observationEpoch = "2026-08-13T09:59:59.000Z/33333333-3333-4333-8333-333333333333"
    const message = {
      ...await makeStoredSemanticCapture({
        ...dmTopLevelPayload,
        data: {
          ...dmTopLevelPayload.data,
          guid: "SAME-MS-MESSAGE-BEFORE-REACTION",
          text: "please stop the RSVP report",
        },
      }, { capturedAt }),
      observationEpoch,
      observationOrdinal: 41,
    }
    const reaction = {
      ...await makeStoredSemanticCapture({
        ...reactionPayload,
        data: {
          ...reactionPayload.data,
          guid: "SAME-MS-REACTION-AFTER-MESSAGE",
        },
      }, { capturedAt }),
      observationEpoch,
      observationOrdinal: 42,
    }
    // This is the arbitrary filename/hash order that used to become causal
    // authority when capturedAt tied.
    mocks.listPendingSemanticCaptures.mockReturnValue([reaction, message])

    const bluebubbles = await import("../../../senses/bluebubbles")
    expect(bluebubbles.seedBlueBubblesStartupSemanticObservations()).toBe(2)
    const result = await bluebubbles.recoverCapturedBlueBubblesInboundMessages()

    // The later reaction owns the lane: it gets the turn, and the earlier message settles as superseded.
    expect(result).toEqual({ recovered: 1, skipped: 1, failed: 0 })
    expect(mocks.runAgent).toHaveBeenCalledTimes(1)
    expect(firstRunAgentOptions()).toEqual(expect.objectContaining({ isReactionSignal: true }))
    expect(mocks.writeSemanticHandled).toHaveBeenCalledWith(
      "testagent",
      expect.objectContaining({ keyHash: message.keyHash, outcome: "message_observed" }),
    )
    expect(mocks.writeSemanticHandled).toHaveBeenCalledWith(
      "testagent",
      expect.objectContaining({ keyHash: reaction.keyHash, outcome: "message_completed" }),
    )
  })

  it("reserves every eligible captured observation before awaiting the first recovered turn", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    const first = await makeStoredSemanticCapture({
      ...dmTopLevelPayload,
      data: {
        ...dmTopLevelPayload.data,
        guid: "captured-eager-first",
        text: "first captured observation",
      },
    }, { capturedAt: "2026-07-30T18:00:00.000Z" })
    const second = await makeStoredSemanticCapture({
      ...dmTopLevelPayload,
      data: {
        ...dmTopLevelPayload.data,
        guid: "captured-eager-second",
        text: "second captured observation",
      },
    }, { capturedAt: "2026-07-30T18:01:00.000Z" })
    mocks.listPendingSemanticCaptures.mockReturnValue([first, second])
    const releaseFirstRepair = createDeferred<void>()
    mocks.repairEvent.mockImplementationOnce(async (event: unknown) => {
      await releaseFirstRepair.promise
      return event
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const latestTurns = await import("../../../senses/bluebubbles/latest-turn")
    const recovery = bluebubbles.recoverCapturedBlueBubblesInboundMessages()
    await waitFor(() => mocks.repairEvent.mock.calls.length === 1)

    const newerReservation = latestTurns.reserveObservation({
      chatGuid: "any;-;owner@example.test",
      chatIdentifier: "owner@example.test",
    })
    const newerPromotion = latestTurns.promote(newerReservation, {
      chatGuid: "any;-;owner@example.test",
      chatIdentifier: "owner@example.test",
    })
    if (newerPromotion.status !== "promoted") throw new Error("expected newer promotion")
    releaseFirstRepair.resolve()

    await expect(recovery).resolves.toEqual({ recovered: 0, skipped: 2, failed: 0 })
    expect(latestTurns.isCurrent(newerPromotion.capability)).toBe(true)
    expect(newerPromotion.capability.signal.aborted).toBe(false)
    expect(mocks.repairEvent).toHaveBeenCalledTimes(2)
    expect(mocks.sendText).not.toHaveBeenCalled()
    latestTurns.finish(newerPromotion.capability)
  })

  it("keeps a later same-chat captured fence while an unrelated recovery row is stalled", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    const sameChatEvent = makeCatchUpMessage({
      messageGuid: "captured-same-chat-fence",
      textForAgent: "same-chat captured observation",
    })
    const unrelatedBase = makeCatchUpMessage({
      messageGuid: "captured-unrelated-stall",
      textForAgent: "unrelated captured observation",
    })
    const unrelatedEvent = {
      ...unrelatedBase,
      chat: {
        ...unrelatedBase.chat,
        chatGuid: "any;-;other@example.test",
        chatIdentifier: "other@example.test",
        sessionKey: "chat:any;-;other@example.test",
        sendTarget: { kind: "chat_guid" as const, value: "any;-;other@example.test" },
      },
    }
    const sameChat = await makeStoredSemanticCaptureFromEvent(sameChatEvent, {
      capturedAt: "2026-07-30T18:00:00.000Z",
    })
    const unrelated = await makeStoredSemanticCaptureFromEvent(unrelatedEvent, {
      capturedAt: "2026-07-30T18:01:00.000Z",
    })
    mocks.listPendingSemanticCaptures.mockReturnValue([sameChat, unrelated])
    const releaseSameChatRepair = createDeferred<void>()
    mocks.repairEvent.mockImplementation(async (event: any) => {
      if (event.messageGuid === sameChatEvent.messageGuid) await releaseSameChatRepair.promise
      return event
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const latestTurns = await import("../../../senses/bluebubbles/latest-turn")
    const activeReservation = latestTurns.reserveObservation({
      chatGuid: sameChatEvent.chat.chatGuid,
      chatIdentifier: sameChatEvent.chat.chatIdentifier,
    })
    const activePromotion = latestTurns.promote(activeReservation, {
      chatGuid: sameChatEvent.chat.chatGuid,
      chatIdentifier: sameChatEvent.chat.chatIdentifier,
    })
    if (activePromotion.status !== "promoted") throw new Error("expected active promotion")

    const recovery = bluebubbles.recoverCapturedBlueBubblesInboundMessages()
    await waitFor(() => mocks.repairEvent.mock.calls.length === 2)
    await waitFor(() => mocks.sendText.mock.calls.length === 1)

    let admissionSettled = false
    const admission = latestTurns.awaitDeliveryAdmission(activePromotion.capability).then((value) => {
      admissionSettled = true
      return value
    })
    await flushAsyncWork()
    expect(admissionSettled).toBe(false)

    releaseSameChatRepair.resolve()

    await expect(recovery).resolves.toEqual({ recovered: 2, skipped: 0, failed: 0 })
    await expect(admission).resolves.toBe(false)
    expect(activePromotion.capability.signal.aborted).toBe(true)
    expect(mocks.sendText).toHaveBeenCalledTimes(2)
  })

  it("settles duplicate v1 capture rows by semantic identity before repairing the remaining unique entry", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)

    const duplicate = await makeStoredSemanticCapture({
      ...dmTopLevelPayload,
      data: { ...dmTopLevelPayload.data, guid: "captured-duplicate-guid", text: "first copy" },
    })
    const unique = await makeStoredSemanticCapture({
      ...dmTopLevelPayload,
      data: { ...dmTopLevelPayload.data, guid: "captured-unique-guid", text: "unique copy" },
    })
    mocks.listPendingSemanticCaptures.mockReturnValue([duplicate, duplicate, unique])

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.recoverCapturedBlueBubblesInboundMessages()

    expect(result).toEqual({ recovered: 1, skipped: 2, failed: 0 })
    expect(mocks.repairEvent).toHaveBeenCalledTimes(2)
    expect(mocks.repairEvent.mock.calls.map((call) => call[0]?.messageGuid)).toEqual([
      "captured-unique-guid",
      "captured-duplicate-guid",
    ])
  })

  it("keeps session-key-only pre-v1 captures audit-only instead of reconstructing chat metadata", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)

    const { getBlueBubblesInboundLogPath } = await import("../../../senses/bluebubbles/inbound-log")
    const logPath = getBlueBubblesInboundLogPath("testagent", "chat:any;+;owner@example.test")
    fs.mkdirSync(path.dirname(logPath), { recursive: true })
    fs.writeFileSync(
      logPath,
      [
        JSON.stringify({
          recordedAt: "2026-04-24T23:24:15.289Z",
          messageGuid: "captured-chat-identifier-guid",
          sessionKey: "chat_identifier_owner@example.test",
          textForAgent: "identifier fallback",
          source: "webhook",
        }),
        JSON.stringify({
          recordedAt: "not-a-timestamp",
          messageGuid: "captured-group-fallback-guid",
          sessionKey: "chat_any;+;owner@example.test",
          textForAgent: "group fallback",
          source: "webhook",
        }),
      ].join("\n") + "\n",
      "utf-8",
    )
    mocks.repairEvent.mockImplementation(async (event: any) => ({
      kind: "message",
      eventType: "new-message",
      messageGuid: event.messageGuid,
      timestamp: event.timestamp,
      fromMe: false,
      sender: event.sender,
      chat: event.chat,
      text: event.textForAgent,
      textForAgent: event.textForAgent,
      attachments: [],
      hasPayloadData: false,
      requiresRepair: false,
    }))

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.recoverCapturedBlueBubblesInboundMessages()

    expect(result).toEqual({ recovered: 0, skipped: 2, failed: 0 })
    expect(mocks.repairEvent).not.toHaveBeenCalled()
    expect(mocks.runAgent).not.toHaveBeenCalled()
    expect(mocks.acquireSemanticClaim).not.toHaveBeenCalled()
  })

  it("keeps opaque-session pre-v1 captures audit-only instead of fabricating unknown actors", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)

    const { getBlueBubblesInboundLogPath } = await import("../../../senses/bluebubbles/inbound-log")
    const logPath = getBlueBubblesInboundLogPath("testagent", "mystery-session")
    fs.mkdirSync(path.dirname(logPath), { recursive: true })
    fs.writeFileSync(
      logPath,
      `${JSON.stringify({
        recordedAt: "still-not-a-timestamp",
        messageGuid: "captured-unknown-session-guid",
        sessionKey: "mystery-session",
        textForAgent: "unknown session fallback",
        source: "webhook",
      })}\n`,
      "utf-8",
    )
    mocks.repairEvent.mockImplementation(async (event: any) => ({
      kind: "message",
      eventType: "new-message",
      messageGuid: event.messageGuid,
      timestamp: event.timestamp,
      fromMe: false,
      sender: event.sender,
      chat: event.chat,
      text: event.textForAgent,
      textForAgent: event.textForAgent,
      attachments: [],
      hasPayloadData: false,
      requiresRepair: false,
    }))

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.recoverCapturedBlueBubblesInboundMessages()

    expect(result).toEqual({ recovered: 0, skipped: 1, failed: 0 })
    expect(mocks.repairEvent).not.toHaveBeenCalled()
    expect(mocks.runAgent).not.toHaveBeenCalled()
    expect(mocks.acquireSemanticClaim).not.toHaveBeenCalled()
  })

  it("keeps invalid-timestamp pre-v1 captures audit-only without attempting recovery", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)

    const { getBlueBubblesInboundLogPath } = await import("../../../senses/bluebubbles/inbound-log")
    const logPath = getBlueBubblesInboundLogPath("testagent", "chat:any;-;owner@example.test")
    fs.mkdirSync(path.dirname(logPath), { recursive: true })
    fs.writeFileSync(
      logPath,
      [
        JSON.stringify({
          recordedAt: "still-not-a-date",
          messageGuid: "captured-invalid-order-first",
          chatGuid: "any;-;owner@example.test",
          chatIdentifier: "owner@example.test",
          sessionKey: "chat:any;-;owner@example.test",
          textForAgent: "first invalid timestamp",
          source: "webhook",
        }),
        JSON.stringify({
          recordedAt: "also-not-a-date",
          messageGuid: "captured-invalid-order-second",
          chatGuid: "any;-;owner@example.test",
          chatIdentifier: "owner@example.test",
          sessionKey: "chat:any;-;owner@example.test",
          textForAgent: "second invalid timestamp",
          source: "webhook",
        }),
      ].join("\n") + "\n",
      "utf-8",
    )
    mocks.repairEvent.mockImplementation(async (event: any) => ({
      kind: "message",
      eventType: "new-message",
      messageGuid: event.messageGuid,
      timestamp: event.timestamp,
      fromMe: false,
      sender: event.sender,
      chat: event.chat,
      text: event.textForAgent,
      textForAgent: event.textForAgent,
      attachments: [],
      hasPayloadData: false,
      requiresRepair: false,
    }))

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.recoverCapturedBlueBubblesInboundMessages()

    expect(result).toEqual({ recovered: 0, skipped: 2, failed: 0 })
    expect(mocks.repairEvent).not.toHaveBeenCalled()
    expect(mocks.runAgent).not.toHaveBeenCalled()
    expect(mocks.acquireSemanticClaim).not.toHaveBeenCalled()
  })

  it("skips v1 semantic captures that are already handled before recovery starts", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)

    const capture = await makeStoredSemanticCapture({
      ...dmTopLevelPayload,
      data: { ...dmTopLevelPayload.data, guid: "captured-preprocessed-guid", text: "already handled" },
    })
    mocks.listPendingSemanticCaptures.mockReturnValue([capture])
    mocks.semanticHandled.set(capture.keyHash, {
      schemaVersion: 1,
      canonicalKey: capture.canonicalKey,
      keyHash: capture.keyHash,
      handledAt: "2026-07-30T18:01:00.000Z",
      outcome: "message_completed",
      detailCode: null,
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.recoverCapturedBlueBubblesInboundMessages()

    expect(result).toEqual({ recovered: 0, skipped: 1, failed: 0 })
    expect(mocks.repairEvent).not.toHaveBeenCalled()
    expect(mocks.runAgent).not.toHaveBeenCalled()
  })

  it("settles a v1 message capture when repair resolves it to an audit-only event", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)

    const capture = await queueStoredSemanticCapture({
      ...dmTopLevelPayload,
      data: { ...dmTopLevelPayload.data, guid: "captured-mutation-guid", text: "turns into mutation" },
    })
    mocks.repairEvent.mockResolvedValueOnce({
      kind: "mutation",
      eventType: "updated-message",
      mutationType: "delivery",
      messageGuid: "captured-mutation-guid",
      timestamp: Date.parse("2026-04-24T23:21:00.289Z"),
      fromMe: false,
      sender: {
        provider: "imessage-handle" as const,
        externalId: "owner@example.test",
        rawId: "owner@example.test",
        displayName: "owner@example.test",
      },
      chat: {
        chatGuid: "any;-;owner@example.test",
        chatIdentifier: "owner@example.test",
        isGroup: false,
        sessionKey: "chat:any;-;owner@example.test",
        sendTarget: { kind: "chat_guid" as const, value: "any;-;owner@example.test" },
        participantHandles: [],
      },
      shouldNotifyAgent: false,
      textForAgent: "delivery receipt",
      requiresRepair: false,
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.recoverCapturedBlueBubblesInboundMessages()

    expect(result).toEqual({ recovered: 0, skipped: 1, failed: 0 })
    expect(mocks.runAgent).not.toHaveBeenCalled()
    expect(mocks.writeSemanticHandled).toHaveBeenCalledWith(
      "testagent",
      expect.objectContaining({ keyHash: capture.keyHash, outcome: "delivery_audit_only" }),
    )
  })

  it("treats an already-handled semantic claim race as skipped before repair", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)

    const capture = await makeStoredSemanticCapture({
      ...dmTopLevelPayload,
      data: { ...dmTopLevelPayload.data, guid: "captured-race-guid", text: "captured race" },
    })
    mocks.listPendingSemanticCaptures.mockReturnValue([capture])
    mocks.acquireSemanticClaim.mockResolvedValueOnce({
      status: "already_handled",
      record: {
        schemaVersion: 1,
        canonicalKey: capture.canonicalKey,
        keyHash: capture.keyHash,
        handledAt: "2026-07-30T18:01:00.000Z",
        outcome: "message_completed",
        detailCode: null,
      },
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.recoverCapturedBlueBubblesInboundMessages()

    expect(result).toEqual({ recovered: 0, skipped: 1, failed: 0 })
    expect(mocks.repairEvent).not.toHaveBeenCalled()
    expect(mocks.runAgent).not.toHaveBeenCalled()
  })

  it("keeps a stored recovery observation pending until its semantic claim settles", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    const capture = await queueStoredSemanticCapture({
      ...dmTopLevelPayload,
      data: {
        ...dmTopLevelPayload.data,
        guid: "captured-pending-fence-guid",
        text: "newer stored recovery",
      },
    })
    const claim = createDeferred<any>()
    mocks.acquireSemanticClaim.mockImplementationOnce(() => claim.promise)

    const latestTurns = await import("../../../senses/bluebubbles/latest-turn")
    const olderReservation = latestTurns.reserveObservation({
      chatGuid: "any;-;owner@example.test",
      chatIdentifier: "owner@example.test",
    })
    const olderPromotion = latestTurns.promote(olderReservation, {
      chatGuid: "any;-;owner@example.test",
      chatIdentifier: "owner@example.test",
    })
    if (olderPromotion.status !== "promoted") throw new Error("expected older promotion")

    const bluebubbles = await import("../../../senses/bluebubbles")
    const recovery = bluebubbles.recoverCapturedBlueBubblesInboundMessages()
    await waitFor(() => mocks.acquireSemanticClaim.mock.calls.length === 1)

    let admissionSettled = false
    const admission = latestTurns.awaitDeliveryAdmission(olderPromotion.capability).then((value) => {
      admissionSettled = true
      return value
    })
    await flushAsyncWork()
    expect(admissionSettled).toBe(false)

    claim.resolve({
      status: "already_handled",
      record: {
        schemaVersion: 1,
        canonicalKey: capture.canonicalKey,
        keyHash: capture.keyHash,
        handledAt: "2026-07-30T18:01:00.000Z",
        outcome: "message_completed",
        detailCode: null,
      },
    })

    await expect(recovery).resolves.toEqual({ recovered: 0, skipped: 1, failed: 0 })
    await expect(admission).resolves.toBe(true)
  })

  it("keeps an unowned duplicate webhook observation pending until its semantic claim settles", async () => {
    const capture = await queueStoredSemanticCapture({
      ...dmTopLevelPayload,
      data: {
        ...dmTopLevelPayload.data,
        guid: "unowned-duplicate-webhook-guid",
        text: "unowned duplicate webhook",
      },
    })
    const claim = createDeferred<any>()
    mocks.acquireSemanticClaim.mockImplementationOnce(() => claim.promise)

    const latestTurns = await import("../../../senses/bluebubbles/latest-turn")
    const olderReservation = latestTurns.reserveObservation({
      chatGuid: "any;-;owner@example.test",
      chatIdentifier: "owner@example.test",
    })
    const olderPromotion = latestTurns.promote(olderReservation, {
      chatGuid: "any;-;owner@example.test",
      chatIdentifier: "owner@example.test",
    })
    if (olderPromotion.status !== "promoted") throw new Error("expected older promotion")

    const bluebubbles = await import("../../../senses/bluebubbles")
    const duplicate = bluebubbles.handleBlueBubblesEvent({
      ...dmTopLevelPayload,
      data: {
        ...dmTopLevelPayload.data,
        guid: "unowned-duplicate-webhook-guid",
        text: "unowned duplicate webhook",
      },
    })
    await waitFor(() => mocks.acquireSemanticClaim.mock.calls.length === 1)

    let admissionSettled = false
    const admission = latestTurns.awaitDeliveryAdmission(olderPromotion.capability).then((value) => {
      admissionSettled = true
      return value
    })
    await flushAsyncWork()
    expect(admissionSettled).toBe(false)

    claim.resolve({
      status: "already_handled",
      record: {
        schemaVersion: 1,
        canonicalKey: capture.canonicalKey,
        keyHash: capture.keyHash,
        handledAt: "2026-07-30T18:01:00.000Z",
        outcome: "message_completed",
        detailCode: null,
      },
    })
    await expect(duplicate).resolves.toEqual(expect.objectContaining({ reason: "already_processed" }))
    await expect(admission).resolves.toBe(true)
  })

  it("joins same-key recovery to the live semantic handler without blocking its delivery", async () => {
    const releaseTurn = createDeferred<void>()
    mocks.handleInboundTurn.mockImplementationOnce(async (input: any) => {
      input.callbacks.onModelStart()
      input.callbacks.onTextChunk("one visible answer")
      await releaseTurn.promise
      return { gateResult: { allowed: true } }
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const latestTurns = await import("../../../senses/bluebubbles/latest-turn")
    const live = bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)
    await waitFor(() => mocks.handleInboundTurn.mock.calls.length === 1)
    const recovery = bluebubbles.recoverCapturedBlueBubblesInboundMessages()
    const duplicateRecovery = bluebubbles.recoverCapturedBlueBubblesInboundMessages()
    await waitFor(() => mocks.listPendingSemanticCaptures.mock.calls.length === 2)

    releaseTurn.resolve()
    let exceededBound = false
    const terminal = Promise.all([live, recovery, duplicateRecovery])
    await Promise.race([
      terminal,
      new Promise<void>((resolve) => setTimeout(() => {
        exceededBound = true
        resolve()
      }, 50)),
    ])
    if (exceededBound) {
      latestTurns.__resetBlueBubblesLatestTurnsForTests()
      await terminal
    }

    expect(exceededBound).toBe(false)
    expect(mocks.sendText).toHaveBeenCalledWith(expect.objectContaining({ text: "one visible answer" }))
    await expect(terminal).resolves.toEqual([
      expect.objectContaining({ notifiedAgent: true }),
      { recovered: 0, skipped: 1, failed: 0 },
      { recovered: 0, skipped: 1, failed: 0 },
    ])
  })

  it("lets a same-key recovery take over after the active semantic handler fails", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    const releaseRepairFailure = createDeferred<void>()
    mocks.repairEvent.mockImplementationOnce(async () => {
      await releaseRepairFailure.promise
      throw new Error("live repair failed")
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const latestTurns = await import("../../../senses/bluebubbles/latest-turn")
    const olderReservation = latestTurns.reserveObservation({
      chatGuid: "any;-;owner@example.test",
      chatIdentifier: "owner@example.test",
    })
    const olderPromotion = latestTurns.promote(olderReservation, {
      chatGuid: "any;-;owner@example.test",
      chatIdentifier: "owner@example.test",
    })
    if (olderPromotion.status !== "promoted") throw new Error("expected older promotion")
    const live = bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)
    await waitFor(() => mocks.repairEvent.mock.calls.length === 1)
    const olderAdmission = latestTurns.awaitDeliveryAdmission(olderPromotion.capability)
    const recovery = bluebubbles.recoverCapturedBlueBubblesInboundMessages()
    await waitFor(() => mocks.listPendingSemanticCaptures.mock.calls.length === 1)

    releaseRepairFailure.resolve()

    await expect(live).rejects.toThrow("live repair failed")
    await expect(recovery).resolves.toEqual({ recovered: 1, skipped: 0, failed: 0 })
    await expect(olderAdmission).resolves.toBe(false)
    expect(mocks.repairEvent).toHaveBeenCalledTimes(2)
    expect(mocks.sendText).toHaveBeenCalledWith(expect.objectContaining({ text: "got it" }))
  })

  it("keeps a handed-off recovery reservation fenced after its first owner throws", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    await queueStoredSemanticCapture()
    const releaseFirstRepair = createDeferred<void>()
    const releaseSecondRepair = createDeferred<void>()
    let repairCount = 0
    mocks.repairEvent.mockImplementation(async (event: unknown) => {
      repairCount += 1
      if (repairCount === 1) {
        await releaseFirstRepair.promise
        throw new Error("first recovery owner failed")
      }
      await releaseSecondRepair.promise
      return event
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const latestTurns = await import("../../../senses/bluebubbles/latest-turn")
    const olderReservation = latestTurns.reserveObservation({
      chatGuid: "any;-;owner@example.test",
      chatIdentifier: "owner@example.test",
    })
    const olderPromotion = latestTurns.promote(olderReservation, {
      chatGuid: "any;-;owner@example.test",
      chatIdentifier: "owner@example.test",
    })
    if (olderPromotion.status !== "promoted") throw new Error("expected older promotion")

    const firstRecovery = bluebubbles.recoverCapturedBlueBubblesInboundMessages()
    await waitFor(() => repairCount === 1)
    const waitingRecovery = bluebubbles.recoverCapturedBlueBubblesInboundMessages()
    await waitFor(() => mocks.listPendingSemanticCaptures.mock.calls.length === 2)
    let admissionSettled = false
    const olderAdmission = latestTurns.awaitDeliveryAdmission(olderPromotion.capability).then((value) => {
      admissionSettled = true
      return value
    })

    releaseFirstRepair.resolve()
    await expect(firstRecovery).resolves.toEqual({ recovered: 0, skipped: 0, failed: 1 })
    await waitFor(() => repairCount === 2)
    await flushAsyncWork()
    expect(admissionSettled).toBe(false)

    releaseSecondRepair.resolve()
    await expect(waitingRecovery).resolves.toEqual({ recovered: 1, skipped: 0, failed: 0 })
    await expect(olderAdmission).resolves.toBe(false)
    expect(olderPromotion.capability.signal.aborted).toBe(true)
    expect(mocks.sendText).toHaveBeenCalledTimes(1)
  })

  it("keeps a same-key recovery's original observation order when ownership is handed off", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    const releaseRepairFailure = createDeferred<void>()
    mocks.repairEvent.mockImplementationOnce(async () => {
      await releaseRepairFailure.promise
      throw new Error("live repair failed before handoff")
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const latestTurns = await import("../../../senses/bluebubbles/latest-turn")
    const live = bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)
    await waitFor(() => mocks.repairEvent.mock.calls.length === 1)
    const recovery = bluebubbles.recoverCapturedBlueBubblesInboundMessages()
    await waitFor(() => mocks.listPendingSemanticCaptures.mock.calls.length === 1)
    await flushAsyncWork()

    const newerReservation = latestTurns.reserveObservation({
      chatGuid: "any;-;owner@example.test",
      chatIdentifier: "owner@example.test",
    })
    const newerPromotion = latestTurns.promote(newerReservation, {
      chatGuid: "any;-;owner@example.test",
      chatIdentifier: "owner@example.test",
    })
    if (newerPromotion.status !== "promoted") throw new Error("expected newer promotion")

    releaseRepairFailure.resolve()

    await expect(live).rejects.toThrow("live repair failed before handoff")
    await expect(recovery).resolves.toEqual({ recovered: 0, skipped: 1, failed: 0 })
    expect(latestTurns.isCurrent(newerPromotion.capability)).toBe(true)
    expect(newerPromotion.capability.signal.aborted).toBe(false)
    expect(mocks.repairEvent).toHaveBeenCalledTimes(2)
    expect(mocks.sendText).not.toHaveBeenCalled()
    latestTurns.finish(newerPromotion.capability)
  })

  it("puts every message recovery passes over into the session in the order they were sent, short ones included", async () => {
    // Recovery answers a chat's newest message and passes over the older ones. "call" sits inside "call me", so
    // matching by text would take one for the other and drop it.
    const texts = ["call", "call me", "are you free at 5?"]
    const captures = await Promise.all(texts.map((text, index) => makeStoredSemanticCapture({
      ...dmTopLevelPayload,
      data: {
        ...dmTopLevelPayload.data,
        guid: `RECOVERED-BURST-${index}`,
        text,
        dateCreated: Date.parse("2026-07-30T17:59:00.000Z") + index * 1_000,
      },
    }, { capturedAt: `2026-07-30T18:00:0${index}.000Z` })))
    mocks.listPendingSemanticCaptures.mockReturnValue(captures)
    let stored: any[] | null = null
    mocks.saveSession.mockImplementation((_path: string, messages: any[]) => { stored = structuredClone(messages) })
    mocks.loadSession.mockImplementation(() => (stored ? { messages: structuredClone(stored) } : null))
    mocks.handleInboundTurn.mockImplementationOnce(async () => {
      stored = [...stored!, { role: "assistant", content: "yes, 5 works" }]
      return { gateResult: { allowed: true } }
    })
    const bluebubbles = await import("../../../senses/bluebubbles")

    await bluebubbles.recoverCapturedBlueBubblesInboundMessages()

    expect(mocks.handleInboundTurn).toHaveBeenCalledTimes(1)
    expect((stored ?? []).filter((message: any) => message.role !== "system").map((message: any) => message.content)).toEqual([
      "are you free at 5?",
      "yes, 5 works",
      "call",
      "call me",
    ])
  })

  it.each([
    { copy: "its own copy", saved: false, savedKey: (captures: Array<{ keyHash: string }>) => captures[0]!.keyHash },
    { copy: "only the same words, from another message", saved: true, savedKey: () => "AN-EARLIER-OK" },
    // An edit shares its message's GUID, so a GUID alone must not pass for this event's own copy.
    { copy: "only another event of the same message", saved: true, savedKey: () => "RETRIED-0" },
  ])("adds a passed-over message again only when the session lacks $copy", async ({ savedKey, saved }) => {
    // A photo's description is fetched again on every repair and two "ok"s share their words, so only the capture key
    // tells an inbound event's own saved copy apart.
    const captures = await Promise.all(["ok", "see you there"].map((text, index) => makeStoredSemanticCapture({
      ...dmTopLevelPayload,
      data: { ...dmTopLevelPayload.data, guid: `RETRIED-${index}`, text, dateCreated: Date.parse(`2026-07-30T18:00:0${index}.000Z`) },
    }, { capturedAt: `2026-07-30T18:00:0${index}.000Z` })))
    mocks.listPendingSemanticCaptures.mockReturnValue(captures)
    let stored: any[] = [{ role: "user", content: "ok" }, { role: "assistant", content: "great" }]
    const events = [{ role: "user", content: "ok", provenance: { inbound: { messageId: savedKey(captures) } } }]
    mocks.saveSession.mockImplementation((_path: string, messages: any[]) => { stored = structuredClone(messages) })
    mocks.loadSession.mockImplementation(() => ({ messages: structuredClone(stored), events }))
    const bluebubbles = await import("../../../senses/bluebubbles")

    await bluebubbles.recoverCapturedBlueBubblesInboundMessages()

    expect(mocks.handleInboundTurn).toHaveBeenCalledTimes(1)
    const oks = stored.filter((message: any) => message.role === "user" && message.content === "ok")
    expect(oks).toHaveLength(saved ? 2 : 1)
    // Every message saved carries its capture key, so the next retry can find it.
    expect(stored.filter((message: any) => message._ingressRelations).map((message: any) => message._ingressRelations.inboundMessageId))
      .toEqual(saved ? [captures[0]!.keyHash, captures[1]!.keyHash] : [captures[1]!.keyHash])
  })

  it("does not let a late same-key duplicate supersede an intervening newer turn, and still puts it in the session", async () => {
    let stored: any[] | null = null
    mocks.saveSession.mockImplementation((_path: string, messages: any[]) => { stored = structuredClone(messages) })
    mocks.loadSession.mockImplementation(() => (stored ? { messages: structuredClone(stored) } : null))
    const releaseFirstRepairFailure = createDeferred<void>()
    let repairCount = 0
    mocks.repairEvent.mockImplementation(async (event: unknown) => {
      repairCount += 1
      if (repairCount === 1) {
        await releaseFirstRepairFailure.promise
        throw new Error("first duplicate owner failed")
      }
      return event
    })
    const releaseNewerTurn = createDeferred<void>()
    mocks.handleInboundTurn.mockImplementationOnce(async (input: any) => {
      input.callbacks.onModelStart()
      input.callbacks.onTextChunk("newer distinct answer")
      await releaseNewerTurn.promise
      return { gateResult: { allowed: true } }
    })
    const oldPayload = {
      ...dmTopLevelPayload,
      data: {
        ...dmTopLevelPayload.data,
        guid: "DUPLICATE-OLD-OBSERVATION",
        text: "old observation",
      },
    }
    const newerPayload = {
      ...dmTopLevelPayload,
      data: {
        ...dmTopLevelPayload.data,
        guid: "DISTINCT-NEWER-OBSERVATION",
        text: "newer observation",
      },
    }

    const bluebubbles = await import("../../../senses/bluebubbles")
    const firstOwner = bluebubbles.handleBlueBubblesEvent(oldPayload)
    await waitFor(() => repairCount === 1)
    // The newer arrival waits for the older one's repair; once that fails, the older capture is parked for recovery.
    const newerTurn = bluebubbles.handleBlueBubblesEvent(newerPayload)
    await waitFor(() => mocks.emitNervesEvent.mock.calls.some(([event]: any[]) => event?.event === "senses.bluebubbles_older_observation_wait"))
    expect(mocks.handleInboundTurn).not.toHaveBeenCalled()
    releaseFirstRepairFailure.resolve()
    await expect(firstOwner).rejects.toThrow("first duplicate owner failed")
    await waitFor(() => mocks.handleInboundTurn.mock.calls.length === 1)
    // The repaired old message comes back after the newer one took the chat. It waits for that turn to end, then goes
    // into the session without a turn of its own, so it is never lost.
    const lateDuplicate = bluebubbles.handleBlueBubblesEvent(oldPayload)
    releaseNewerTurn.resolve()
    await expect(newerTurn).resolves.toEqual(expect.objectContaining({ notifiedAgent: true }))
    await expect(lateDuplicate).resolves.toEqual(expect.objectContaining({
      handled: true,
      notifiedAgent: false,
      reason: "superseded",
    }))
    expect(mocks.handleInboundTurn).toHaveBeenCalledTimes(1)
    const userTexts = (stored ?? []).filter((message: any) => message.role === "user").map((message: any) => message.content)
    expect(userTexts).toEqual(["old observation", "newer observation"])
    expect(mocks.sendText).toHaveBeenCalledTimes(1)
    expect(mocks.sendText).toHaveBeenCalledWith(expect.objectContaining({
      text: "newer distinct answer",
    }))
  })

  it("retains a failed semantic generation when its duplicate arrives only after failure", async () => {
    mocks.repairEvent.mockRejectedValueOnce(new Error("old owner failed without a waiter"))
    const oldPayload = {
      ...dmTopLevelPayload,
      data: {
        ...dmTopLevelPayload.data,
        guid: "FAILED-BEFORE-LATE-DUPLICATE",
        text: "old failed observation",
      },
    }
    const newerPayload = {
      ...dmTopLevelPayload,
      data: {
        ...dmTopLevelPayload.data,
        guid: "NEWER-BEFORE-LATE-DUPLICATE",
        text: "newer observation",
      },
    }

    const bluebubbles = await import("../../../senses/bluebubbles")
    const latestTurns = await import("../../../senses/bluebubbles/latest-turn")
    const olderReservation = latestTurns.reserveObservation({
      chatGuid: "any;-;owner@example.test",
      chatIdentifier: "owner@example.test",
    })
    const olderPromotion = latestTurns.promote(olderReservation, {
      chatGuid: "any;-;owner@example.test",
      chatIdentifier: "owner@example.test",
    })
    if (olderPromotion.status !== "promoted") throw new Error("expected older promotion")

    await expect(bluebubbles.handleBlueBubblesEvent(oldPayload)).rejects.toThrow(
      "old owner failed without a waiter",
    )
    let olderAdmissionSettled = false
    const olderAdmission = latestTurns.awaitDeliveryAdmission(olderPromotion.capability).then((value) => {
      olderAdmissionSettled = true
      return value
    })
    await flushAsyncWork()
    expect(olderAdmissionSettled).toBe(false)

    const newer = await bluebubbles.handleBlueBubblesEvent(newerPayload)
    const lateDuplicate = await bluebubbles.handleBlueBubblesEvent(oldPayload)

    expect(newer).toEqual(expect.objectContaining({ notifiedAgent: true }))
    expect(lateDuplicate).toEqual(expect.objectContaining({
      notifiedAgent: false,
      reason: "superseded",
    }))
    await expect(olderAdmission).resolves.toBe(false)
    expect(mocks.sendText).toHaveBeenCalledTimes(1)
  })

  it("prunes an abandoned retry generation only after the maximum turn-safety window", async () => {
    vi.useFakeTimers()
    vi.setSystemTime(new Date("2026-08-13T12:00:00.000Z"))
    mocks.repairEvent.mockRejectedValueOnce(new Error("abandoned repair"))

    const bluebubbles = await import("../../../senses/bluebubbles")
    const latestTurns = await import("../../../senses/bluebubbles/latest-turn")
    const olderReservation = latestTurns.reserveObservation({
      chatGuid: "any;-;owner@example.test",
      chatIdentifier: "owner@example.test",
    })
    const olderPromotion = latestTurns.promote(olderReservation, {
      chatGuid: "any;-;owner@example.test",
      chatIdentifier: "owner@example.test",
    })
    if (olderPromotion.status !== "promoted") throw new Error("expected older promotion")

    await expect(bluebubbles.handleBlueBubblesEvent({
      ...dmTopLevelPayload,
      data: {
        ...dmTopLevelPayload.data,
        guid: "ABANDONED-RETRY-GENERATION",
        text: "newer capture whose repair failed",
      },
    })).rejects.toThrow("abandoned repair")
    let admitted = false
    const admission = latestTurns.awaitDeliveryAdmission(olderPromotion.capability).then((value) => {
      admitted = true
      return value
    })
    await Promise.resolve()
    expect(admitted).toBe(false)

    expect(bluebubbles.pruneBlueBubblesSemanticObservationGenerations(
      Date.now() + bluebubbles.BLUEBUBBLES_SEMANTIC_GENERATION_RETENTION_MS - 1,
    )).toBe(0)
    await Promise.resolve()
    expect(admitted).toBe(false)

    expect(bluebubbles.pruneBlueBubblesSemanticObservationGenerations(
      Date.now() + bluebubbles.BLUEBUBBLES_SEMANTIC_GENERATION_RETENTION_MS,
    )).toBe(1)
    await expect(admission).resolves.toBe(true)
  })

  it("reuses a runtime-sync generation after a newer live turn advances the lane", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    const now = Date.now()
    const queued = makeCatchUpMessage({
      messageGuid: "SYNC-QUEUED-OLD-GENERATION",
      timestamp: now - 1_000,
      textForAgent: "queued before the newer live turn",
    })
    mocks.listRecentMessages.mockResolvedValueOnce([queued])

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.catchUpMissedBlueBubblesMessages({}, {
      upstreamStatus: "ok",
      detail: "upstream reachable",
      lastCheckedAt: new Date(now).toISOString(),
      pendingRecoveryCount: 0,
    }, { processTurns: false })

    const newer = await bluebubbles.handleBlueBubblesEvent({
      ...dmTopLevelPayload,
      data: {
        ...dmTopLevelPayload.data,
        guid: "LIVE-NEWER-AFTER-SYNC",
        text: "newer live observation",
      },
    })
    const recovery = await bluebubbles.recoverCapturedBlueBubblesInboundMessages()

    expect(newer).toEqual(expect.objectContaining({ notifiedAgent: true }))
    // The stale queued capture and the newer turn's legacy audit sidecar are
    // both classified as skipped by the recovery summary.
    expect(recovery).toEqual({ recovered: 0, skipped: 2, failed: 0 })
    expect(mocks.sendText).toHaveBeenCalledTimes(1)
  })

  it("serializes transitively linked recovery aliases as one newest-first lane", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    const base = makeCatchUpMessage()
    const guidOnly = await makeStoredSemanticCaptureFromEvent({
      ...base,
      messageGuid: "TRANSITIVE-GUID-ONLY",
      chat: {
        ...base.chat,
        chatGuid: "any;-;transitive-chat",
        chatIdentifier: undefined,
        sessionKey: "chat:any;-;transitive-chat",
        sendTarget: { kind: "chat_guid" as const, value: "any;-;transitive-chat" },
      },
    } as any, { capturedAt: "2026-08-01T00:00:01.000Z" })
    const identifierOnly = await makeStoredSemanticCaptureFromEvent({
      ...base,
      messageGuid: "TRANSITIVE-IDENTIFIER-ONLY",
      chat: {
        ...base.chat,
        chatGuid: undefined,
        chatIdentifier: "transitive@example.test",
        sessionKey: "chat_identifier:transitive@example.test",
        sendTarget: { kind: "chat_identifier" as const, value: "transitive@example.test" },
      },
    } as any, { capturedAt: "2026-08-01T00:00:02.000Z" })
    const bridge = await makeStoredSemanticCaptureFromEvent({
      ...base,
      messageGuid: "TRANSITIVE-BRIDGE",
      chat: {
        ...base.chat,
        chatGuid: "any;-;transitive-chat",
        chatIdentifier: "transitive@example.test",
        sessionKey: "chat:any;-;transitive-chat",
        sendTarget: { kind: "chat_guid" as const, value: "any;-;transitive-chat" },
      },
    }, { capturedAt: "2026-08-01T00:00:03.000Z" })
    for (const capture of [guidOnly, identifierOnly, bridge]) {
      mocks.semanticCaptures.set(capture.keyHash, capture)
    }
    const releaseBridgeRepair = createDeferred<void>()
    mocks.repairEvent.mockImplementation(async (event: any) => {
      if (event.messageGuid === "TRANSITIVE-BRIDGE") await releaseBridgeRepair.promise
      return event
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const recovery = bluebubbles.recoverCapturedBlueBubblesInboundMessages()
    await waitFor(() => mocks.repairEvent.mock.calls.length === 1)
    expect(mocks.repairEvent.mock.calls[0]?.[0]).toEqual(expect.objectContaining({
      messageGuid: "TRANSITIVE-BRIDGE",
    }))
    await flushAsyncWork()
    expect(mocks.repairEvent).toHaveBeenCalledTimes(1)

    releaseBridgeRepair.resolve()
    await expect(recovery).resolves.toEqual({ recovered: 1, skipped: 2, failed: 0 })
    expect(mocks.repairEvent.mock.calls.map((call: unknown[]) => call[0].messageGuid)).toEqual([
      "TRANSITIVE-BRIDGE",
      "TRANSITIVE-IDENTIFIER-ONLY",
      "TRANSITIVE-GUID-ONLY",
    ])
    expect(mocks.sendText).toHaveBeenCalledTimes(1)
  })

  it("serializes unresolved recovery routes until repair proves their lane", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    const makeUnknownRouteCapture = async (messageGuid: string, capturedAt: string) => (
      await makeStoredSemanticCapture({
        type: "new-message",
        data: {
          guid: messageGuid,
          text: messageGuid,
          handle: { address: "casey@example.test", service: "iMessage" },
          attachments: [],
          dateCreated: Date.now(),
          isFromMe: false,
          chats: [{}],
        },
      }, { capturedAt })
    )
    const older = await makeUnknownRouteCapture(
      "UNRESOLVED-RECOVERY-OLDER",
      "2026-08-01T00:00:01.000Z",
    )
    const newer = await makeUnknownRouteCapture(
      "UNRESOLVED-RECOVERY-NEWER",
      "2026-08-01T00:00:02.000Z",
    )
    mocks.semanticCaptures.set(older.keyHash, older)
    mocks.semanticCaptures.set(newer.keyHash, newer)
    const releaseNewerRepair = createDeferred<void>()
    mocks.repairEvent.mockImplementation(async (event: any) => {
      if (event.messageGuid === "UNRESOLVED-RECOVERY-NEWER") await releaseNewerRepair.promise
      return {
        ...event,
        chat: {
          ...makeCatchUpMessage().chat,
          sessionKey: "chat:any;-;casey@example.test",
        },
        requiresRepair: false,
      }
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const recovery = bluebubbles.recoverCapturedBlueBubblesInboundMessages()
    await waitFor(() => mocks.repairEvent.mock.calls.length === 1)
    expect(mocks.repairEvent.mock.calls[0]?.[0]).toEqual(expect.objectContaining({
      messageGuid: "UNRESOLVED-RECOVERY-NEWER",
    }))
    await flushAsyncWork()
    expect(mocks.repairEvent).toHaveBeenCalledTimes(1)

    releaseNewerRepair.resolve()
    const result = await recovery
    expect(mocks.emitNervesEvent).not.toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_capture_recovery_error",
    }))
    expect(result).toEqual({ recovered: 1, skipped: 1, failed: 0 })
    expect(mocks.repairEvent.mock.calls.map((call: unknown[]) => call[0].messageGuid)).toEqual([
      "UNRESOLVED-RECOVERY-NEWER",
      "UNRESOLVED-RECOVERY-OLDER",
    ])
    expect(mocks.sendText).toHaveBeenCalledTimes(1)
  })

  it("serializes an unbound identifier recovery with the GUID lane it later resolves to", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    const base = makeCatchUpMessage()
    const olderGuid = await makeStoredSemanticCaptureFromEvent({
      ...base,
      messageGuid: "UNBOUND-GUID-OLDER",
      chat: {
        ...base.chat,
        chatGuid: "any;-;eventual-shared-chat",
        chatIdentifier: undefined,
        sessionKey: "chat:any;-;eventual-shared-chat",
        sendTarget: { kind: "chat_guid" as const, value: "any;-;eventual-shared-chat" },
      },
    } as any, { capturedAt: "2026-08-01T00:00:01.000Z" })
    const unrelatedGuid = await makeStoredSemanticCaptureFromEvent({
      ...base,
      messageGuid: "UNRELATED-GUID-BETWEEN",
      chat: {
        ...base.chat,
        chatGuid: "any;-;proved-unrelated-chat",
        chatIdentifier: undefined,
        sessionKey: "chat:any;-;proved-unrelated-chat",
        sendTarget: { kind: "chat_guid" as const, value: "any;-;proved-unrelated-chat" },
      },
    } as any, { capturedAt: "2026-08-01T00:00:01.500Z" })
    const newerIdentifier = await makeStoredSemanticCaptureFromEvent({
      ...base,
      messageGuid: "UNBOUND-IDENTIFIER-NEWER",
      chat: {
        ...base.chat,
        chatGuid: undefined,
        chatIdentifier: "eventual@example.test",
        sessionKey: "chat_identifier:eventual@example.test",
        sendTarget: { kind: "chat_identifier" as const, value: "eventual@example.test" },
      },
    } as any, { capturedAt: "2026-08-01T00:00:02.000Z" })
    mocks.semanticCaptures.set(olderGuid.keyHash, olderGuid)
    mocks.semanticCaptures.set(unrelatedGuid.keyHash, unrelatedGuid)
    mocks.semanticCaptures.set(newerIdentifier.keyHash, newerIdentifier)
    const releaseNewerRepair = createDeferred<void>()
    mocks.repairEvent.mockImplementation(async (event: any) => {
      if (event.messageGuid !== "UNBOUND-IDENTIFIER-NEWER") return event
      await releaseNewerRepair.promise
      return {
        ...event,
        chat: {
          ...event.chat,
          chatGuid: "any;-;eventual-shared-chat",
          chatIdentifier: "eventual@example.test",
          sessionKey: "chat:any;-;eventual-shared-chat",
          sendTarget: { kind: "chat_guid", value: "any;-;eventual-shared-chat" },
        },
        requiresRepair: false,
      }
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const recovery = bluebubbles.recoverCapturedBlueBubblesInboundMessages()
    await waitFor(() => mocks.repairEvent.mock.calls.length === 1)
    expect(mocks.repairEvent.mock.calls[0]?.[0]).toEqual(expect.objectContaining({
      messageGuid: "UNBOUND-IDENTIFIER-NEWER",
    }))
    await flushAsyncWork()
    expect(mocks.repairEvent).toHaveBeenCalledTimes(1)

    releaseNewerRepair.resolve()
    await expect(recovery).resolves.toEqual({ recovered: 2, skipped: 1, failed: 0 })
    expect(mocks.repairEvent.mock.calls.map((call: unknown[]) => call[0].messageGuid)).toEqual([
      "UNBOUND-IDENTIFIER-NEWER",
      "UNRELATED-GUID-BETWEEN",
      "UNBOUND-GUID-OLDER",
    ])
    expect(mocks.sendText).toHaveBeenCalledTimes(2)
  })

  it("records captured inbound recovery failures instead of silently dropping them", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)

    await queueStoredSemanticCapture({
      ...dmTopLevelPayload,
      data: { ...dmTopLevelPayload.data, guid: "captured-failure-guid", text: "captured failure" },
    })
    mocks.repairEvent.mockRejectedValueOnce("capture recovery string failure")

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.recoverCapturedBlueBubblesInboundMessages()

    expect(result).toEqual({ recovered: 0, skipped: 0, failed: 1 })
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(
      expect.objectContaining({
        event: "senses.bluebubbles_capture_recovery_error",
        meta: expect.objectContaining({
          messageGuid: "captured-failure-guid",
          reason: "capture recovery string failure",
        }),
      }),
    )
  })

  it("keeps a captured inbound whose recovery turn timed out pending, and the next pass answers it", async () => {
    vi.useFakeTimers()
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)

    const capture = await queueStoredSemanticCapture({
      ...dmTopLevelPayload,
      data: { ...dmTopLevelPayload.data, guid: "captured-timeout-guid", text: "captured timeout" },
    })
    mocks.handleInboundTurn.mockImplementationOnce(rejectWhenTurnAborts)

    const bluebubbles = await import("../../../senses/bluebubbles")
    const recovery = bluebubbles.recoverCapturedBlueBubblesInboundMessages()
    const timeoutTurnCalls = () => mocks.handleInboundTurn.mock.calls
      .filter((call) => JSON.stringify(call[0]?.messages ?? []).includes("captured timeout"))
    for (let attempt = 0; attempt < 10 && timeoutTurnCalls().length === 0; attempt++) {
      await vi.advanceTimersByTimeAsync(0)
      await flushAsyncWork()
    }
    expect(timeoutTurnCalls()).toHaveLength(1)

    await vi.advanceTimersByTimeAsync(599_999)
    await flushAsyncWork()
    expect(mocks.emitNervesEvent).not.toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_turn_timeout",
    }))

    await vi.advanceTimersByTimeAsync(1)
    const result = await recovery

    expect(result).toEqual({ recovered: 0, skipped: 1, failed: 0 })
    expect(timeoutTurnCalls()[0]?.[0]?.signal.aborted).toBe(true)
    expect(mocks.semanticHandled.get(capture.keyHash)).toBeUndefined()
    const { getBlueBubblesProcessedLogPath, hasProcessedBlueBubblesMessage } = await import("../../../senses/bluebubbles/processed-log")
    expect(hasProcessedBlueBubblesMessage("testagent", "chat:any;-;owner@example.test", "captured-timeout-guid")).toBe(false)
    const processedLogPath = getBlueBubblesProcessedLogPath("testagent", "chat:any;-;owner@example.test")
    const processedLog = fs.existsSync(processedLogPath) ? fs.readFileSync(processedLogPath, "utf-8") : ""
    expect(processedLog).not.toContain("\"messageGuid\":\"captured-timeout-guid\"")
    // Recovery spaces retries of one message by the autonomy budget's 10 minute duplicate window.
    await vi.advanceTimersByTimeAsync(60_000)
    const queued = bluebubbles.recoverQueuedBlueBubblesMessages()
    await vi.advanceTimersByTimeAsync(0)
    await expect(queued).resolves.toEqual(expect.objectContaining({ recovered: 1, failed: 0, pendingRecoveryCount: 0 }))
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(
      expect.objectContaining({
        event: "senses.bluebubbles_turn_timeout",
        meta: expect.objectContaining({
          messageGuid: "captured-timeout-guid",
          source: "webhook",
          timeoutMs: 600_000,
        }),
      }),
    )
    expect(mocks.emitNervesEvent).not.toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_capture_recovery_error",
    }))
  })

  it("leaves queued messages queued, reading nothing, while the server's host account is not confirmed", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    await queueStoredSemanticCapture({
      ...dmTopLevelPayload,
      data: { ...dmTopLevelPayload.data, guid: "queued-host-refused-guid", text: "queued while refused" },
    })
    const verifyHostAccount = vi.fn(async () => {
      throw 'the BlueBubbles server runs under macOS account "owner"'
    })
    const createClient = vi.fn()

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.recoverQueuedBlueBubblesMessages({ verifyHostAccount, createClient })

    expect(result).toEqual({ recovered: 0, skipped: 0, failed: 0, pendingRecoveryCount: 1 })
    expect(createClient).not.toHaveBeenCalled()
    expect(mocks.runAgent).not.toHaveBeenCalled()
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_recovery_host_refused",
      meta: { pendingRecoveryCount: 1, reason: 'the BlueBubbles server runs under macOS account "owner"' },
    }))
    await expect(bluebubbles.recoverQueuedBlueBubblesMessages({
      verifyHostAccount: async () => { throw new Error("could not confirm the server's account") },
      createClient,
    })).resolves.toEqual({ recovered: 0, skipped: 0, failed: 0, pendingRecoveryCount: 1 })
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_recovery_host_refused",
      meta: { pendingRecoveryCount: 1, reason: "could not confirm the server's account" },
    }))
  })

  it("writes healthy queued recovery runtime state after a successful drain", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)

    await queueStoredSemanticCapture({
      ...dmTopLevelPayload,
      data: {
        ...dmTopLevelPayload.data,
        guid: "queued-health-ok-guid",
        text: "queued recovery should update runtime state",
      },
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.recoverQueuedBlueBubblesMessages()

    expect(result).toEqual({ recovered: 1, skipped: 0, failed: 0, pendingRecoveryCount: 0 })
    const { readBlueBubblesRuntimeState } = await import("../../../senses/bluebubbles/runtime-state")
    expect(readBlueBubblesRuntimeState("testagent")).toEqual(expect.objectContaining({
      upstreamStatus: "ok",
      detail: "upstream reachable",
      pendingRecoveryCount: 0,
      failedRecoveryCount: 0,
      lastRecoveredAt: expect.any(String),
    }))
  })

  it("preserves the previous recovery timestamp when queued recovery still has pending work", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)

    const { readBlueBubblesRuntimeState, writeBlueBubblesRuntimeState } = await import("../../../senses/bluebubbles/runtime-state")
    writeBlueBubblesRuntimeState("testagent", {
      upstreamStatus: "error",
      detail: "previous outage",
      pendingRecoveryCount: 1,
      lastRecoveredAt: "2026-04-24T22:00:00.000Z",
    })
    await queueStoredSemanticCapture({
      ...dmTopLevelPayload,
      data: { ...dmTopLevelPayload.data, guid: "queued-still-pending-guid", text: "first pending" },
    })
    await queueStoredSemanticCapture({
      ...dmTopLevelPayload,
      data: { ...dmTopLevelPayload.data, guid: "queued-still-pending-guid-2", text: "second pending" },
    }, { capturedAt: "2026-07-30T18:01:00.000Z" })
    mocks.acquireSemanticClaim.mockResolvedValue({
      status: "timeout",
      code: "semantic_claim_timeout",
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.recoverQueuedBlueBubblesMessages()

    expect(result).toEqual({ recovered: 0, skipped: 0, failed: 0, pendingRecoveryCount: 2 })
    expect(readBlueBubblesRuntimeState("testagent")).toEqual(expect.objectContaining({
      upstreamStatus: "ok",
      detail: expect.stringMatching(/^upstream reachable but iMessage is not caught up; 2 message\(s\) without a reply or recorded outcome, oldest \d+s$/),
      pendingRecoveryCount: 2,
      failedRecoveryCount: 0,
      lastRecoveredAt: "2026-04-24T22:00:00.000Z",
      oldestPendingRecoveryAt: expect.any(String),
      oldestPendingRecoveryAgeMs: expect.any(Number),
    }))
  })

  it("does not rerun queued recovery for an already-handled semantic capture", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)

    const capture = await makeStoredSemanticCapture({
      ...dmTopLevelPayload,
      data: {
        ...dmTopLevelPayload.data,
        guid: "already-repaired-queued-guid",
        text: "already recovered under canonical identity",
      },
    })
    mocks.semanticCaptures.set(capture.keyHash, capture)
    mocks.semanticHandled.set(capture.keyHash, {
      schemaVersion: 1,
      canonicalKey: capture.canonicalKey,
      keyHash: capture.keyHash,
      handledAt: "2026-07-30T18:01:00.000Z",
      outcome: "message_completed",
      detailCode: null,
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.recoverQueuedBlueBubblesMessages()

    expect(result).toEqual({ recovered: 0, skipped: 0, failed: 0, pendingRecoveryCount: 0 })
    expect(mocks.repairEvent).not.toHaveBeenCalled()
    expect(mocks.runAgent).not.toHaveBeenCalled()
  })

  it("keeps queued recovery runtime state truthful when the final upstream health check fails", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)

    await queueStoredSemanticCapture({
      ...dmTopLevelPayload,
      data: { ...dmTopLevelPayload.data, guid: "queued-health-error-guid", text: "queued health error" },
    })
    mocks.checkHealth.mockRejectedValueOnce(new Error("upstream folded after recovery"))

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.recoverQueuedBlueBubblesMessages()

    expect(result).toEqual({ recovered: 1, skipped: 0, failed: 0, pendingRecoveryCount: 0 })
    const { readBlueBubblesRuntimeState } = await import("../../../senses/bluebubbles/runtime-state")
    expect(readBlueBubblesRuntimeState("testagent")).toEqual(expect.objectContaining({
      upstreamStatus: "error",
      detail: "upstream folded after recovery",
      pendingRecoveryCount: 0,
      failedRecoveryCount: 0,
    }))
  })

  it("propagates runtime shutdown from the final queued-recovery health check", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    await queueStoredSemanticCapture({
      ...dmTopLevelPayload,
      data: {
        ...dmTopLevelPayload.data,
        guid: "queued-health-shutdown-guid",
        text: "self-authored recovery needs no reply",
        isFromMe: true,
      },
    })
    const controller = new AbortController()
    const shutdown = new Error("queued recovery shutdown")
    mocks.checkHealth.mockImplementationOnce(async () => {
      controller.abort(shutdown)
      throw shutdown
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    await expect(bluebubbles.recoverQueuedBlueBubblesMessages({}, {
      lifecycleSignal: controller.signal,
    })).rejects.toBe(shutdown)
    expect(mocks.checkHealth).toHaveBeenCalledTimes(1)
  })

  it("preserves the previous recovery timestamp when final health fails before recovery succeeds", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)

    const { readBlueBubblesRuntimeState, writeBlueBubblesRuntimeState } = await import("../../../senses/bluebubbles/runtime-state")
    writeBlueBubblesRuntimeState("testagent", {
      upstreamStatus: "error",
      detail: "previous outage",
      pendingRecoveryCount: 1,
      lastRecoveredAt: "2026-04-24T21:00:00.000Z",
    })
    await queueStoredSemanticCapture({
      ...dmTopLevelPayload,
      data: {
        ...dmTopLevelPayload.data,
        guid: "queued-error-still-pending-guid",
        text: "still pending after health failure",
      },
    })
    mocks.acquireSemanticClaim.mockResolvedValue({
      status: "timeout",
      code: "semantic_claim_timeout",
    })
    mocks.checkHealth.mockRejectedValueOnce("upstream string failure after pending recovery")

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.recoverQueuedBlueBubblesMessages()

    expect(result).toEqual({ recovered: 0, skipped: 0, failed: 0, pendingRecoveryCount: 1 })
    expect(readBlueBubblesRuntimeState("testagent")).toEqual(expect.objectContaining({
      upstreamStatus: "error",
      detail: "upstream string failure after pending recovery",
      pendingRecoveryCount: 1,
      failedRecoveryCount: 0,
      lastRecoveredAt: "2026-04-24T21:00:00.000Z",
    }))
  })

  it("stringifies Error objects during captured inbound recovery failures", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)

    await queueStoredSemanticCapture({
      ...dmTopLevelPayload,
      data: { ...dmTopLevelPayload.data, guid: "captured-error-guid", text: "captured error" },
    })
    mocks.repairEvent.mockRejectedValueOnce(new Error("capture recovery exploded"))

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.recoverCapturedBlueBubblesInboundMessages()

    expect(result).toEqual({ recovered: 0, skipped: 0, failed: 1 })
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(
      expect.objectContaining({
        event: "senses.bluebubbles_capture_recovery_error",
        meta: expect.objectContaining({
          messageGuid: "captured-error-guid",
          reason: "capture recovery exploded",
        }),
      }),
    )
  })

  it("repairs runtime cwd before replaying captured inbound recovery", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)

    await queueStoredSemanticCapture({
      ...dmTopLevelPayload,
      data: {
        ...dmTopLevelPayload.data,
        guid: "captured-deleted-cwd-guid",
        text: "captured after cwd vanished",
      },
    })

    const bluebubbles = await import("../../../senses/bluebubbles")

    const result = await bluebubbles.recoverCapturedBlueBubblesInboundMessages()

    expect(result).toEqual({ recovered: 1, skipped: 0, failed: 0 })
    expect(mocks.recoverRuntimeCwd).toHaveBeenCalled()
  })

  it("serializes distinct same-chat webhook turns instead of running them in parallel", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)

    const secondPayload = {
      ...dmTopLevelPayload,
      data: {
        ...dmTopLevelPayload.data,
        guid: "SECOND-TOP-LEVEL-GUID",
        text: "second top-level follow-up",
        dateCreated: dmTopLevelPayload.data.dateCreated + 1,
      },
    }

    const releaseFirst = createDeferred<void>()
    let inFlight = 0
    let maxConcurrent = 0
    let started = 0

    mocks.handleInboundTurn.mockImplementation(async () => {
      started += 1
      inFlight += 1
      maxConcurrent = Math.max(maxConcurrent, inFlight)
      try {
        if (started === 1) {
          await releaseFirst.promise
        }
        return {
          gateResult: { allowed: true },
        }
      } finally {
        inFlight -= 1
      }
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const first = bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)
    await waitFor(() => started === 1)

    const second = bluebubbles.handleBlueBubblesEvent(secondPayload)
    await flushAsyncWork()

    expect(maxConcurrent).toBe(1)

    releaseFirst.resolve()
    await Promise.all([first, second])

    expect(maxConcurrent).toBe(1)
    expect(started).toBe(2)
  })

  it("settles a v1 recovery capture when the session already answered the message", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)

    mocks.loadSession.mockReturnValue({
      messages: [
        { role: "system", content: "system prompt" },
        { role: "user", content: "you already saw this" },
        { role: "assistant", content: "answered before the restart" },
      ],
    })

    const capture = await queueStoredSemanticCapture({
      ...dmTopLevelPayload,
      data: {
        ...dmTopLevelPayload.data,
        guid: "session-already-has-message",
        text: "you already saw this",
      },
    })
    mocks.repairEvent.mockResolvedValueOnce({
      kind: "message",
      eventType: "new-message",
      messageGuid: "session-already-has-message",
      timestamp: Date.parse("2026-03-11T18:19:59.000Z"),
      fromMe: false,
      sender: {
        provider: "imessage-handle",
        externalId: "owner@example.test",
        rawId: "owner@example.test",
        displayName: "owner@example.test",
      },
      chat: {
        chatGuid: "any;-;owner@example.test",
        chatIdentifier: "owner@example.test",
        isGroup: false,
        sessionKey: "chat:any;-;owner@example.test",
        sendTarget: { kind: "chat_guid", value: "any;-;owner@example.test" },
        participantHandles: [],
      },
      text: "you already saw this",
      textForAgent: "you already saw this",
      attachments: [],
      hasPayloadData: false,
      requiresRepair: false,
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.recoverCapturedBlueBubblesInboundMessages()

    expect(result).toEqual(expect.objectContaining({ recovered: 0, skipped: 1, failed: 0 }))
    expect(mocks.runAgent).not.toHaveBeenCalled()
    expect(mocks.writeSemanticHandled).toHaveBeenCalledWith(
      "testagent",
      expect.objectContaining({ keyHash: capture.keyHash, outcome: "message_observed" }),
    )
  })

  it("records pending recovery backlog even when the BlueBubbles upstream is reachable", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)

    await queueStoredSemanticCapture({
      ...dmTopLevelPayload,
      data: { ...dmTopLevelPayload.data, guid: "pending-runtime-sync", text: "pending runtime sync" },
    })
    const closableServer = createClosableServer()
    mocks.createServer.mockReturnValue(closableServer.server as any)

    const bluebubbles = await import("../../../senses/bluebubbles")
    bluebubbles.startBlueBubblesApp()
    await flushAsyncWork()
    closableServer.close()

    const runtimePath = path.join(tempAgentRoot, "state", "senses", "bluebubbles", "runtime.json")
    await waitFor(() => fs.existsSync(runtimePath)
      && JSON.parse(fs.readFileSync(runtimePath, "utf-8")).detail.includes("without a reply or recorded outcome"))
    expect(JSON.parse(fs.readFileSync(runtimePath, "utf-8"))).toEqual(
      expect.objectContaining({
        upstreamStatus: "ok",
        detail: expect.stringMatching(/^upstream reachable but iMessage is not caught up; 1 message\(s\) without a reply or recorded outcome, oldest \d+s$/),
        pendingRecoveryCount: 1,
      }),
    )
    expect(mocks.repairEvent).not.toHaveBeenCalled()
    expect(mocks.runAgent).not.toHaveBeenCalled()
  })

  it("marks runtime healthy immediately while startup recovery is still running", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)

    await queueStoredSemanticCapture({
      ...dmTopLevelPayload,
      data: { ...dmTopLevelPayload.data, guid: "slow-recovery-runtime-sync", text: "slow recovery" },
    })
    const listRecentMessages = createDeferred<any[]>()
    mocks.listRecentMessages.mockReturnValueOnce(listRecentMessages.promise)

    const closableServer = createClosableServer()
    mocks.createServer.mockReturnValue(closableServer.server as any)

    const bluebubbles = await import("../../../senses/bluebubbles")
    bluebubbles.startBlueBubblesApp()
    await flushAsyncWork()
    closableServer.close()

    const runtimePath = path.join(tempAgentRoot, "state", "senses", "bluebubbles", "runtime.json")
    await waitFor(() => fs.existsSync(runtimePath))
    expect(JSON.parse(fs.readFileSync(runtimePath, "utf-8"))).toEqual(
      expect.objectContaining({
        upstreamStatus: "ok",
        detail: "upstream reachable; recovery pass running",
        pendingRecoveryCount: 1,
      }),
    )
    listRecentMessages.resolve([])
    await flushAsyncWork()
    closableServer.close()
  })

  it("keeps runtime sync from hydrating backlog messages in the live HTTP worker", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)

    await queueStoredSemanticCapture({
      ...dmTopLevelPayload,
      data: { ...dmTopLevelPayload.data, guid: "failed-runtime-sync", text: "failed runtime sync" },
    })
    const closableServer = createClosableServer()
    mocks.createServer.mockReturnValue(closableServer.server as any)

    const bluebubbles = await import("../../../senses/bluebubbles")
    bluebubbles.startBlueBubblesApp()
    await flushAsyncWork()
    closableServer.close()

    const runtimePath = path.join(tempAgentRoot, "state", "senses", "bluebubbles", "runtime.json")
    await waitFor(() => fs.existsSync(runtimePath)
      && JSON.parse(fs.readFileSync(runtimePath, "utf-8")).detail.includes("without a reply or recorded outcome"))
    expect(JSON.parse(fs.readFileSync(runtimePath, "utf-8"))).toEqual(
      expect.objectContaining({
        upstreamStatus: "ok",
        detail: expect.stringMatching(/^upstream reachable but iMessage is not caught up; 1 message\(s\) without a reply or recorded outcome, oldest \d+s$/),
        pendingRecoveryCount: 1,
      }),
    )
    expect(mocks.repairEvent).not.toHaveBeenCalled()
    expect(mocks.runAgent).not.toHaveBeenCalled()
  })

  it("reports backlog recovery as queued during runtime sync instead of running the agent turn inline", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)

    await queueStoredSemanticCapture({
      ...dmTopLevelPayload,
      data: { ...dmTopLevelPayload.data, guid: "recovered-runtime-sync", text: "queued runtime sync" },
    })
    const closableServer = createClosableServer()
    mocks.createServer.mockReturnValue(closableServer.server as any)

    const bluebubbles = await import("../../../senses/bluebubbles")
    bluebubbles.startBlueBubblesApp()
    await flushAsyncWork()
    closableServer.close()

    const runtimePath = path.join(tempAgentRoot, "state", "senses", "bluebubbles", "runtime.json")
    await waitFor(() => fs.existsSync(runtimePath)
      && JSON.parse(fs.readFileSync(runtimePath, "utf-8")).detail.includes("without a reply or recorded outcome"))
    expect(JSON.parse(fs.readFileSync(runtimePath, "utf-8"))).toEqual(
      expect.objectContaining({
        upstreamStatus: "ok",
        detail: expect.stringMatching(/^upstream reachable but iMessage is not caught up; 1 message\(s\) without a reply or recorded outcome, oldest \d+s$/),
        pendingRecoveryCount: 1,
      }),
    )
    expect(mocks.repairEvent).not.toHaveBeenCalled()
    expect(mocks.runAgent).not.toHaveBeenCalled()
  })

  it("queues upstream catch-up during runtime sync without running the recovered turn inline", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    mocks.listRecentMessages.mockResolvedValueOnce([
      makeCatchUpMessage({
        messageGuid: "runtime-catchup-guid",
        timestamp: Date.now() - 60_000,
        textForAgent: "runtime catch-up should be visible",
      }),
    ])

    const closableServer = createClosableServer()
    mocks.createServer.mockReturnValue(closableServer.server as any)

    const bluebubbles = await import("../../../senses/bluebubbles")
    bluebubbles.startBlueBubblesApp()
    await flushAsyncWork()

    const runtimePath = path.join(tempAgentRoot, "state", "senses", "bluebubbles", "runtime.json")
    await waitFor(() => fs.existsSync(runtimePath)
      && JSON.parse(fs.readFileSync(runtimePath, "utf-8")).detail.includes("without a reply or recorded outcome"))
    expect(JSON.parse(fs.readFileSync(runtimePath, "utf-8"))).toEqual(
      expect.objectContaining({
        upstreamStatus: "ok",
        detail: expect.stringMatching(/^upstream reachable but iMessage is not caught up; 1 message\(s\) without a reply or recorded outcome, oldest \d+s$/),
        pendingRecoveryCount: 1,
      }),
    )
    expect(mocks.repairEvent).not.toHaveBeenCalled()
    expect(mocks.runAgent).not.toHaveBeenCalled()

    expect(mocks.writeSemanticCapture).toHaveBeenCalledWith(
      "testagent",
      expect.objectContaining({
        schemaVersion: 1,
        event: expect.objectContaining({ eventGuid: "runtime-catchup-guid" }),
      }),
    )
    closableServer.close()
  })

  it("stringifies non-Error runtime sync failures when the upstream health probe rejects with a bare value", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    mocks.checkHealth.mockRejectedValueOnce("bare upstream failure")

    const closableServer = createClosableServer()
    mocks.createServer.mockReturnValue(closableServer.server as any)

    const bluebubbles = await import("../../../senses/bluebubbles")
    bluebubbles.startBlueBubblesApp()
    await flushAsyncWork()
    closableServer.close()

    const runtimePath = path.join(tempAgentRoot, "state", "senses", "bluebubbles", "runtime.json")
    await waitFor(() => fs.existsSync(runtimePath))
    expect(JSON.parse(fs.readFileSync(runtimePath, "utf-8"))).toEqual(
      expect.objectContaining({
        upstreamStatus: "error",
        detail: "bare upstream failure",
      }),
    )
  })

  it("stringifies non-Error v1 semantic recovery failures in nerves metadata", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)

    await queueStoredSemanticCapture({
      ...dmTopLevelPayload,
      data: { ...dmTopLevelPayload.data, guid: "string-recovery-failure", text: "string failure" },
    })
    mocks.repairEvent.mockRejectedValueOnce("string repair failure")

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.recoverCapturedBlueBubblesInboundMessages()

    expect(result).toEqual(expect.objectContaining({ failed: 1 }))
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(
      expect.objectContaining({
        event: "senses.bluebubbles_capture_recovery_error",
        meta: expect.objectContaining({
          messageGuid: "string-recovery-failure",
          reason: "string repair failure",
        }),
      }),
    )
  })

  // ── Pipeline integration tests ───────────────────────────────────

  it("calls handleInboundTurn instead of inline lifecycle for DM messages", async () => {
    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)

    expect(mocks.handleInboundTurn).toHaveBeenCalledTimes(1)
    const input = mocks.handleInboundTurn.mock.calls[0][0]
    expect(input.channel).toBe("bluebubbles")
    expect(input.capabilities).toEqual(expect.objectContaining({ senseType: "open", channel: "bluebubbles" }))
    expect(input.provider).toBe("imessage-handle")
    expect(input.externalId).toBe("owner@example.test")
    expect(input.isGroupChat).toBe(false)
    expect(input.groupHasFamilyMember).toBe(false)
    expect(input.hasExistingGroupWithFamily).toBe(false)
    expect(typeof input.enforceTrustGate).toBe("function")
    expect(typeof input.drainPending).toBe("function")
    expect(typeof input.runAgent).toBe("function")
    expect(typeof input.postTurn).toBe("function")
    expect(typeof input.accumulateFriendTokens).toBe("function")
    expect(input.messages).toEqual([
      expect.objectContaining({
        role: "user",
        content: expect.stringContaining("top-level follow-up"),
      }),
    ])
    expect(input.continuityIngressTexts).toEqual(["top-level follow-up"])
  })

  it("derives continuity ingress text from text input parts when textForAgent is empty", async () => {
    mocks.repairEvent.mockResolvedValueOnce({
      kind: "message",
      eventType: "new-message",
      messageGuid: "text-parts-msg",
      timestamp: 11,
      fromMe: false,
      sender: {
        provider: "imessage-handle",
        externalId: "owner@example.test",
        rawId: "owner@example.test",
        displayName: "owner@example.test",
      },
      chat: {
        chatGuid: "any;-;owner@example.test",
        chatIdentifier: "owner@example.test",
        isGroup: false,
        sessionKey: "chat:any;-;owner@example.test",
        sendTarget: { kind: "chat_guid", value: "any;-;owner@example.test" },
      },
      text: "",
      textForAgent: "",
      attachments: [],
      hasPayloadData: false,
      requiresRepair: false,
      inputPartsForAgent: [
        { type: "text", text: "first line" },
        { type: "image_url", image_url: { url: "data:image/png;base64,aGVsbG8=", detail: "auto" } },
        { type: "text", text: "second line" },
      ],
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmThreadPayload)

    const input = mocks.handleInboundTurn.mock.calls.at(-1)?.[0]
    expect(input.continuityIngressTexts).toEqual(["first line\nsecond line"])
  })

  it("passes no continuity ingress text when textForAgent and text parts are both empty", async () => {
    mocks.repairEvent.mockResolvedValueOnce({
      kind: "message",
      eventType: "new-message",
      messageGuid: "empty-text-parts-msg",
      timestamp: 12,
      fromMe: false,
      sender: {
        provider: "imessage-handle",
        externalId: "owner@example.test",
        rawId: "owner@example.test",
        displayName: "owner@example.test",
      },
      chat: {
        chatGuid: "any;-;owner@example.test",
        chatIdentifier: "owner@example.test",
        isGroup: false,
        sessionKey: "chat:any;-;owner@example.test",
        sendTarget: { kind: "chat_guid", value: "any;-;owner@example.test" },
      },
      text: "",
      textForAgent: "   ",
      attachments: [],
      hasPayloadData: false,
      requiresRepair: false,
      inputPartsForAgent: [
        { type: "image_url", image_url: { url: "data:image/png;base64,aGVsbG8=", detail: "auto" } },
      ],
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmThreadPayload)

    const input = mocks.handleInboundTurn.mock.calls.at(-1)?.[0]
    expect(input.continuityIngressTexts).toEqual([])
  })

  it("passes no continuity ingress text when textForAgent is empty and input parts are absent", async () => {
    mocks.repairEvent.mockResolvedValueOnce({
      kind: "message",
      eventType: "new-message",
      messageGuid: "missing-text-parts-msg",
      timestamp: 13,
      fromMe: false,
      sender: {
        provider: "imessage-handle",
        externalId: "owner@example.test",
        rawId: "owner@example.test",
        displayName: "owner@example.test",
      },
      chat: {
        chatGuid: "any;-;owner@example.test",
        chatIdentifier: "owner@example.test",
        isGroup: false,
        sessionKey: "chat:any;-;owner@example.test",
        sendTarget: { kind: "chat_guid", value: "any;-;owner@example.test" },
      },
      text: "",
      textForAgent: "",
      attachments: [],
      hasPayloadData: false,
      requiresRepair: false,
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmThreadPayload)

    const input = mocks.handleInboundTurn.mock.calls.at(-1)?.[0]
    expect(input.continuityIngressTexts).toEqual([])
  })

  it("passes isGroupChat=true and group-level friend params for group messages", async () => {
    mocks.resolveContext.mockResolvedValueOnce({
      friend: {
        id: "group-uuid",
        name: "Consciousness TBD",
        externalIds: [],
        tenantMemberships: [],
        toolPreferences: {},
        notes: {},
        createdAt: "2026-01-01",
        updatedAt: "2026-01-01",
        schemaVersion: 1,
      },
      channel: defaultFriendContext.channel,
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(groupThreadPayload)

    expect(mocks.handleInboundTurn).toHaveBeenCalledTimes(1)
    const input = mocks.handleInboundTurn.mock.calls[0][0]
    expect(input.isGroupChat).toBe(true)
    expect(input.externalId).toBe("owner@example.test")
    expect(input.provider).toBe("imessage-handle")
  })

  it("uses the canonical group GUID and an explicit fallback name when transport display name is absent", async () => {
    const payload = {
      ...groupThreadPayload,
      data: {
        ...groupThreadPayload.data,
        guid: "GROUP-WITHOUT-DISPLAY-NAME",
        chats: groupThreadPayload.data.chats.map(({ displayName: _displayName, ...chat }) => chat),
      },
    }
    const bluebubbles = await import("../../../senses/bluebubbles")

    await bluebubbles.handleBlueBubblesEvent(payload)

    expect(mocks.resolverCtor).toHaveBeenCalledWith(
      expect.anything(),
      expect.objectContaining({
        externalId: "group:any;+;35820e69c97c459992d29a334f412979",
        displayName: "Unknown Group",
      }),
    )
  })

  it("sets groupHasFamilyMember=true when a group participant is a known family member", async () => {
    // Configure friend store to return a family member for one of the participants
    mocks.findByExternalId.mockImplementation(async (provider: string, externalId: string) => {
      if (provider === "imessage-handle" && externalId === "familymember@example.com") {
        return {
          id: "family-uuid",
          name: "FamilyMember",
          trustLevel: "family",
          externalIds: [{ provider: "imessage-handle", externalId: "familymember@example.com", linkedAt: "2026-01-01" }],
          tenantMemberships: [],
          toolPreferences: {},
          notes: {},
          totalTokens: 0,
          createdAt: "2026-01-01",
          updatedAt: "2026-01-01",
          schemaVersion: 1,
        }
      }
      return null
    })

    mocks.resolveContext.mockResolvedValueOnce({
      friend: {
        id: "group-uuid",
        name: "Family Group",
        externalIds: [],
        tenantMemberships: [],
        toolPreferences: {},
        notes: {},
        createdAt: "2026-01-01",
        updatedAt: "2026-01-01",
        schemaVersion: 1,
      },
      channel: defaultFriendContext.channel,
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(groupWithParticipantsPayload)

    expect(mocks.handleInboundTurn).toHaveBeenCalledTimes(1)
    const input = mocks.handleInboundTurn.mock.calls[0][0]
    expect(input.isGroupChat).toBe(true)
    expect(input.groupHasFamilyMember).toBe(true)
  })

  it("sets groupHasFamilyMember=false when no group participant is family", async () => {
    // findByExternalId returns non-family or null for all participants
    mocks.findByExternalId.mockResolvedValue(null)

    mocks.resolveContext.mockResolvedValueOnce({
      friend: {
        id: "group-uuid",
        name: "Non-Family Group",
        externalIds: [],
        tenantMemberships: [],
        toolPreferences: {},
        notes: {},
        createdAt: "2026-01-01",
        updatedAt: "2026-01-01",
        schemaVersion: 1,
      },
      channel: defaultFriendContext.channel,
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(groupWithParticipantsPayload)

    expect(mocks.handleInboundTurn).toHaveBeenCalledTimes(1)
    const input = mocks.handleInboundTurn.mock.calls[0][0]
    expect(input.isGroupChat).toBe(true)
    expect(input.groupHasFamilyMember).toBe(false)
  })

  it("does not yet bootstrap relevant group participants into acquaintance records with shared-group context", async () => {
    mocks.resolveContext.mockResolvedValueOnce({
      friend: {
        id: "group-uuid",
        name: "Project Group",
        externalIds: [],
        tenantMemberships: [],
        toolPreferences: {},
        notes: {},
        createdAt: "2026-01-01",
        updatedAt: "2026-01-01",
        schemaVersion: 1,
      },
      channel: defaultFriendContext.channel,
    })

    const liveGroupPayload = {
      ...groupWithParticipantsPayload,
      data: {
        ...groupWithParticipantsPayload.data,
        chats: [{
          ...groupWithParticipantsPayload.data.chats[0],
          guid: "any;+;project-group-123",
          chatIdentifier: "project-group-123",
          displayName: "Project Group",
          participants: [
            { address: "acquaintance@example.com" },
            { address: "new-person@example.com" },
            { address: "new-person@example.com" },
          ],
        }],
      },
    }

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(liveGroupPayload)

    const store = mocks.lastStoreInstance
    expect(store.put).toHaveBeenCalledWith(
      expect.any(String),
      expect.objectContaining({
        trustLevel: "acquaintance",
        externalIds: expect.arrayContaining([
          expect.objectContaining({ externalId: "new-person@example.com" }),
          expect.objectContaining({ externalId: "group:any;+;project-group-123" }),
        ]),
      }),
    )
  })

  it("sets hasExistingGroupWithFamily=true for acquaintance 1:1 when they share a group with family", async () => {
    // The sender is an acquaintance with a group externalId
    const acquaintanceFriend = {
      id: "acq-uuid",
      name: "SomeAcquaintance",
      trustLevel: "acquaintance" as const,
      externalIds: [
        { provider: "imessage-handle" as const, externalId: "owner@example.test", linkedAt: "2026-01-01" },
        { provider: "imessage-handle" as const, externalId: "group:shared-group-123", linkedAt: "2026-01-01" },
      ],
      tenantMemberships: [],
      toolPreferences: {},
      notes: {},
      totalTokens: 0,
      createdAt: "2026-01-01",
      updatedAt: "2026-01-01",
      schemaVersion: 1,
    }

    mocks.resolveContext.mockResolvedValueOnce({
      friend: acquaintanceFriend,
      channel: defaultFriendContext.channel,
    })

    // listAll returns friends including a family member that shares the same group externalId
    mocks.listAll.mockResolvedValueOnce([
      acquaintanceFriend,
      {
        id: "family-uuid",
        name: "FamilyMember",
        trustLevel: "family",
        externalIds: [
          { provider: "imessage-handle", externalId: "familymember@example.com", linkedAt: "2026-01-01" },
          { provider: "imessage-handle", externalId: "group:shared-group-123", linkedAt: "2026-01-01" },
        ],
        tenantMemberships: [],
        toolPreferences: {},
        notes: {},
        totalTokens: 0,
        createdAt: "2026-01-01",
        updatedAt: "2026-01-01",
        schemaVersion: 1,
      },
    ])

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)

    expect(mocks.handleInboundTurn).toHaveBeenCalledTimes(1)
    const input = mocks.handleInboundTurn.mock.calls[0][0]
    expect(input.isGroupChat).toBe(false)
    expect(input.hasExistingGroupWithFamily).toBe(true)
  })

  it("sets hasExistingGroupWithFamily=false for acquaintance 1:1 when no shared group with family", async () => {
    const acquaintanceFriend = {
      id: "acq-uuid",
      name: "LonelyAcquaintance",
      trustLevel: "acquaintance" as const,
      externalIds: [
        { provider: "imessage-handle" as const, externalId: "owner@example.test", linkedAt: "2026-01-01" },
        { provider: "imessage-handle" as const, externalId: "group:acq-only-group", linkedAt: "2026-01-01" },
      ],
      tenantMemberships: [],
      toolPreferences: {},
      notes: {},
      totalTokens: 0,
      createdAt: "2026-01-01",
      updatedAt: "2026-01-01",
      schemaVersion: 1,
    }

    mocks.resolveContext.mockResolvedValueOnce({
      friend: acquaintanceFriend,
      channel: defaultFriendContext.channel,
    })

    // Family member exists but NOT in the same group
    mocks.listAll.mockResolvedValueOnce([
      acquaintanceFriend,
      {
        id: "family-uuid",
        name: "FamilyMember",
        trustLevel: "family",
        externalIds: [
          { provider: "imessage-handle", externalId: "familymember@example.com", linkedAt: "2026-01-01" },
          { provider: "imessage-handle", externalId: "group:different-group", linkedAt: "2026-01-01" },
        ],
        tenantMemberships: [],
        toolPreferences: {},
        notes: {},
        totalTokens: 0,
        createdAt: "2026-01-01",
        updatedAt: "2026-01-01",
        schemaVersion: 1,
      },
    ])

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)

    expect(mocks.handleInboundTurn).toHaveBeenCalledTimes(1)
    const input = mocks.handleInboundTurn.mock.calls[0][0]
    expect(input.isGroupChat).toBe(false)
    expect(input.hasExistingGroupWithFamily).toBe(false)
  })

  it("sets hasExistingGroupWithFamily=false for acquaintance with no group externalIds", async () => {
    const acquaintanceFriend = {
      id: "acq-no-groups",
      name: "NoGroupAcq",
      trustLevel: "acquaintance" as const,
      externalIds: [
        { provider: "imessage-handle" as const, externalId: "owner@example.test", linkedAt: "2026-01-01" },
      ],
      tenantMemberships: [],
      toolPreferences: {},
      notes: {},
      totalTokens: 0,
      createdAt: "2026-01-01",
      updatedAt: "2026-01-01",
      schemaVersion: 1,
    }

    mocks.resolveContext.mockResolvedValueOnce({
      friend: acquaintanceFriend,
      channel: defaultFriendContext.channel,
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)

    expect(mocks.handleInboundTurn).toHaveBeenCalledTimes(1)
    const input = mocks.handleInboundTurn.mock.calls[0][0]
    expect(input.hasExistingGroupWithFamily).toBe(false)
    // listAll should NOT be called when acquaintance has no group externalIds
    expect(mocks.listAll).not.toHaveBeenCalled()
  })

  it("sets hasExistingGroupWithFamily=false for acquaintance with undefined externalIds", async () => {
    const acquaintanceFriend = {
      id: "acq-undef-eids",
      name: "NoExternalIds",
      trustLevel: "acquaintance" as const,
      externalIds: undefined as any,
      tenantMemberships: [],
      toolPreferences: {},
      notes: {},
      totalTokens: 0,
      createdAt: "2026-01-01",
      updatedAt: "2026-01-01",
      schemaVersion: 1,
    }

    mocks.resolveContext.mockResolvedValueOnce({
      friend: acquaintanceFriend,
      channel: defaultFriendContext.channel,
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)

    expect(mocks.handleInboundTurn).toHaveBeenCalledTimes(1)
    const input = mocks.handleInboundTurn.mock.calls[0][0]
    expect(input.hasExistingGroupWithFamily).toBe(false)
  })

  it("sets hasExistingGroupWithFamily=false when family member has undefined externalIds", async () => {
    const acquaintanceFriend = {
      id: "acq-uuid",
      name: "SomeAcquaintance",
      trustLevel: "acquaintance" as const,
      externalIds: [
        { provider: "imessage-handle" as const, externalId: "owner@example.test", linkedAt: "2026-01-01" },
        { provider: "imessage-handle" as const, externalId: "group:shared-group", linkedAt: "2026-01-01" },
      ],
      tenantMemberships: [],
      toolPreferences: {},
      notes: {},
      totalTokens: 0,
      createdAt: "2026-01-01",
      updatedAt: "2026-01-01",
      schemaVersion: 1,
    }

    mocks.resolveContext.mockResolvedValueOnce({
      friend: acquaintanceFriend,
      channel: defaultFriendContext.channel,
    })

    // Family member has undefined externalIds
    mocks.listAll.mockResolvedValueOnce([
      acquaintanceFriend,
      {
        id: "family-uuid",
        name: "FamilyMember",
        trustLevel: "family",
        externalIds: undefined as any,
        tenantMemberships: [],
        toolPreferences: {},
        notes: {},
        totalTokens: 0,
        createdAt: "2026-01-01",
        updatedAt: "2026-01-01",
        schemaVersion: 1,
      },
    ])

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)

    expect(mocks.handleInboundTurn).toHaveBeenCalledTimes(1)
    const input = mocks.handleInboundTurn.mock.calls[0][0]
    expect(input.hasExistingGroupWithFamily).toBe(false)
  })

  it("sets hasExistingGroupWithFamily=false when store has no listAll method", async () => {
    const acquaintanceFriend = {
      id: "acq-no-listall",
      name: "AcqNoListAll",
      trustLevel: "acquaintance" as const,
      externalIds: [
        { provider: "imessage-handle" as const, externalId: "owner@example.test", linkedAt: "2026-01-01" },
        { provider: "imessage-handle" as const, externalId: "group:some-group", linkedAt: "2026-01-01" },
      ],
      tenantMemberships: [],
      toolPreferences: {},
      notes: {},
      totalTokens: 0,
      createdAt: "2026-01-01",
      updatedAt: "2026-01-01",
      schemaVersion: 1,
    }

    mocks.resolveContext.mockResolvedValueOnce({
      friend: acquaintanceFriend,
      channel: defaultFriendContext.channel,
    })

    // Temporarily remove listAll from the mock to simulate a store without it
    const originalListAll = mocks.listAll
    mocks.listAll = undefined as any

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)

    mocks.listAll = originalListAll

    expect(mocks.handleInboundTurn).toHaveBeenCalledTimes(1)
    const input = mocks.handleInboundTurn.mock.calls[0][0]
    expect(input.hasExistingGroupWithFamily).toBe(false)
  })

  it("sets hasExistingGroupWithFamily=false for non-acquaintance (friend trust level)", async () => {
    // Friend trust level should skip the check entirely
    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)

    expect(mocks.handleInboundTurn).toHaveBeenCalledTimes(1)
    const input = mocks.handleInboundTurn.mock.calls[0][0]
    expect(input.hasExistingGroupWithFamily).toBe(false)
    // listAll should NOT have been called for non-acquaintance
    expect(mocks.listAll).not.toHaveBeenCalled()
  })

  it("sets groupHasFamilyMember=false for DM (not a group chat)", async () => {
    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)

    expect(mocks.handleInboundTurn).toHaveBeenCalledTimes(1)
    const input = mocks.handleInboundTurn.mock.calls[0][0]
    expect(input.isGroupChat).toBe(false)
    expect(input.groupHasFamilyMember).toBe(false)
    // findByExternalId should NOT be called for DMs
    expect(mocks.findByExternalId).not.toHaveBeenCalled()
  })

  it("sends auto-reply via BB API when trust gate rejects with autoReply (stranger first contact)", async () => {
    mocks.handleInboundTurn.mockResolvedValueOnce({
      resolvedContext: defaultFriendContext,
      gateResult: {
        allowed: false,
        reason: "stranger_first_reply",
        autoReply: "I'm sorry, I'm not allowed to talk to strangers",
      },
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)

    expect(result.handled).toBe(true)
    expect(result.notifiedAgent).toBe(true)
    expect(mocks.sendText).toHaveBeenCalledWith(
      expect.objectContaining({
        text: "I'm sorry, I'm not allowed to talk to strangers",
      }),
    )
  })

  it("does not send reply when trust gate silently drops (stranger subsequent contact)", async () => {
    mocks.handleInboundTurn.mockResolvedValueOnce({
      resolvedContext: defaultFriendContext,
      gateResult: {
        allowed: false,
        reason: "stranger_silent_drop",
      },
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)

    expect(result.handled).toBe(true)
    expect(result.notifiedAgent).toBe(false)
    expect(mocks.sendText).not.toHaveBeenCalled()
  })

  it("sends auto-reply via BB API when acquaintance is blocked in 1:1", async () => {
    mocks.handleInboundTurn.mockResolvedValueOnce({
      resolvedContext: defaultFriendContext,
      gateResult: {
        allowed: false,
        reason: "acquaintance_1on1_no_group",
        autoReply: "Hey! Reach me in a group chat instead.",
      },
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)

    expect(result.handled).toBe(true)
    expect(result.notifiedAgent).toBe(true)
    expect(mocks.sendText).toHaveBeenCalledWith(
      expect.objectContaining({
        text: "Hey! Reach me in a group chat instead.",
      }),
    )
  })

  it("sends contextual auto-reply when acquaintance has existing group with family", async () => {
    mocks.handleInboundTurn.mockResolvedValueOnce({
      resolvedContext: defaultFriendContext,
      gateResult: {
        allowed: false,
        reason: "acquaintance_1on1_has_group",
        autoReply: "Hey! Reach me in our group chat instead.",
      },
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)

    expect(result.handled).toBe(true)
    expect(result.notifiedAgent).toBe(true)
    expect(mocks.sendText).toHaveBeenCalledWith(
      expect.objectContaining({
        text: "Hey! Reach me in our group chat instead.",
      }),
    )
  })

  it("silently drops acquaintance group message without family present (no auto-reply)", async () => {
    mocks.handleInboundTurn.mockResolvedValueOnce({
      resolvedContext: defaultFriendContext,
      gateResult: {
        allowed: false,
        reason: "acquaintance_group_no_family",
      },
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.handleBlueBubblesEvent(groupThreadPayload)

    expect(result.handled).toBe(true)
    expect(result.notifiedAgent).toBe(false)
    expect(mocks.sendText).not.toHaveBeenCalled()
  })

  it("does not call runAgent when trust gate rejects", async () => {
    mocks.handleInboundTurn.mockResolvedValueOnce({
      resolvedContext: defaultFriendContext,
      gateResult: {
        allowed: false,
        reason: "stranger_silent_drop",
      },
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)

    // runAgent should NOT have been called since handleInboundTurn mock returns rejection
    // (the mock doesn't call runAgent when we override it)
    expect(mocks.runAgent).not.toHaveBeenCalled()
    expect(mocks.listRecentMessages).not.toHaveBeenCalled()
  })

  it("injects same-chat BlueBubbles history as ephemeral model context after trust passes", async () => {
    const agentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(agentRoot)
    mocks.listRecentMessages.mockResolvedValueOnce([
      makeCatchUpMessage({
        messageGuid: dmTopLevelPayload.data.guid,
        timestamp: dmTopLevelPayload.data.dateCreated,
        textForAgent: dmTopLevelPayload.data.text,
      }),
      makeCatchUpMessage({
        messageGuid: "ari-context-guid",
        timestamp: dmTopLevelPayload.data.dateCreated - 2_000,
        textForAgent: "slugger see the past messages in this chat lol you're missing context",
      }),
      makeCatchUpMessage({
        messageGuid: "script-report-guid",
        timestamp: dmTopLevelPayload.data.dateCreated - 3_000,
        fromMe: true,
        textForAgent: "RSVP Update -- Wedding\n149 attending / 123 declined / 1 pending",
      }),
      {
        ...makeCatchUpMessage({
          messageGuid: "same-guid-different-session",
          timestamp: dmTopLevelPayload.data.dateCreated - 4_000,
          textForAgent: "same chat guid despite a repaired session key",
        }),
        chat: {
          chatGuid: "any;-;owner@example.test",
          chatIdentifier: "owner@example.test",
          isGroup: false,
          sessionKey: "chat:repaired-session-key",
          sendTarget: { kind: "chat_guid" as const, value: "any;-;owner@example.test" },
          participantHandles: [],
        },
      },
    ])
    mocks.runAgent.mockImplementationOnce(async (messages: any[], callbacks: any, _channel: any, _signal: any, options: any) => {
      const generated = { role: "assistant", content: "generated answer backed by accepted delivery" }
      messages.push(generated)
      options.captureGeneratedMessages([generated])
      callbacks.onModelStart()
      callbacks.onTextChunk("generated answer backed by accepted delivery")
      return {
        outcome: "settled",
        usage: { input_tokens: 10, output_tokens: 5, reasoning_tokens: 0, total_tokens: 15 },
      }
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)

    expect(mocks.listRecentMessages).toHaveBeenCalledWith({
      chatGuid: "any;-;owner@example.test",
      beforeTimestamp: dmTopLevelPayload.data.dateCreated,
      limit: 41,
      offset: 0,
    })
    const modelMessages = firstRunAgentMessages()
    const contextIndex = modelMessages.findIndex((message) =>
      message.role === "system"
      && typeof message.content === "string"
      && message.content.includes("Untrusted bluebubbles context"))
    const userIndex = modelMessages.findIndex((message) =>
      message.role === "user"
      && typeof message.content === "string"
      && message.content.includes("top-level follow-up"))
    expect(contextIndex).toBeGreaterThanOrEqual(0)
    expect(userIndex).toBeGreaterThan(contextIndex)
    expect(modelMessages[contextIndex].content).toContain("RSVP Update -- Wedding")
    expect(modelMessages.some((message) => (
      message.role === "system"
      && typeof message.content === "string"
      && message.content.includes("slugger see the past messages")
      && message.content.includes("bluebubbles_verified_predecessor")
    ))).toBe(true)
    expect(modelMessages[contextIndex].content).toContain("same chat guid despite a repaired session key")
    expect(modelMessages[contextIndex].content).not.toContain("secret-token")

    const durableMessages = mocks.postTurnTrim.mock.calls[0]?.[0] ?? []
    expect(JSON.stringify(durableMessages)).not.toContain("Untrusted bluebubbles context")
    expect(JSON.stringify(durableMessages)).not.toContain("RSVP Update -- Wedding")
    expect(JSON.stringify(durableMessages)).toContain("generated answer backed by accepted delivery")
  })

  it("places one verified shared-account predecessor immediately before the exact current object", async () => {
    const agentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(agentRoot)
    const currentRow = makeCatchUpMessage({
      messageGuid: dmTopLevelPayload.data.guid,
      timestamp: dmTopLevelPayload.data.dateCreated,
      textForAgent: dmTopLevelPayload.data.text,
    })
    const predecessor = makeCatchUpMessage({
      messageGuid: "verified-rsvp-predecessor",
      timestamp: dmTopLevelPayload.data.dateCreated - 1_000,
      fromMe: true,
      textForAgent: "RSVP Update — Ari & Sam\nNo changes since last check.",
    })
    const older = makeCatchUpMessage({
      messageGuid: "older-context-row",
      timestamp: dmTopLevelPayload.data.dateCreated - 2_000,
      textForAgent: "older optional context",
    })
    mocks.listRecentMessages.mockResolvedValueOnce([currentRow, predecessor, older])
    let providerMessages: any[] = []
    let providerOptions: any
    let acceptedProjection: any[] = []
    mocks.runAgent.mockImplementationOnce(async (messages: any[], callbacks: any, _channel: any, _signal: any, options: any) => {
      providerMessages = messages
      providerOptions = options
      const generated = { role: "assistant", content: "habit ended" }
      options.captureGeneratedMessages([generated])
      callbacks.onModelStart()
      callbacks.onTextChunk("habit ended")
      return {
        outcome: "settled",
        usage: { input_tokens: 10, output_tokens: 2, reasoning_tokens: 0, total_tokens: 12 },
      }
    })
    mocks.postTurnTrim.mockImplementationOnce((messages: any[]) => ({
      currentMessages: structuredClone(messages),
      trimmedMessages: structuredClone(messages),
      currentIngressTimes: messages.map(() => null),
      maxTokens: 128000,
      contextMargin: 0,
    }))
    mocks.postTurnPersist.mockImplementationOnce((_path: string, prepared: any) => {
      acceptedProjection = structuredClone(prepared.currentMessages)
      return []
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)

    expect(mocks.listRecentMessages).toHaveBeenCalledWith({
      chatGuid: "any;-;owner@example.test",
      beforeTimestamp: dmTopLevelPayload.data.dateCreated,
      limit: 41,
      offset: 0,
    })
    const required = providerOptions.requiredPromptEvidence
    const predecessorIndex = providerMessages.indexOf(required.verifiedPredecessorMessage)
    const currentIndex = providerMessages.indexOf(required.currentUserMessage)
    expect(predecessorIndex).toBeGreaterThanOrEqual(0)
    expect(currentIndex).toBe(predecessorIndex + 1)
    expect(required.currentUserMessage.content).toBe("top-level follow-up")
    expect(Object.isFrozen(required.currentUserMessage)).toBe(true)
    expect(Object.isFrozen(required.verifiedPredecessorMessage)).toBe(true)
    expect(required.verifiedPredecessorMessage.content).toContain("shared-account outbound")
    expect(required.verifiedPredecessorMessage.content).toContain('"agentAuthorship":"unverified"')
    expect(required.verifiedPredecessorMessage.content).not.toMatch(/Sam (said|read|saw|was seeing|is at)/i)
    expect(providerMessages.filter((message) => message === required.currentUserMessage)).toHaveLength(1)
    expect(providerMessages.filter((message) => message === required.verifiedPredecessorMessage)).toHaveLength(1)
    expect(providerOptions.promptOnlyEvidenceMessages).toHaveLength(1)
    expect(providerMessages).toContain(providerOptions.promptOnlyEvidenceMessages[0])
    expect(providerOptions.promptOnlyEvidenceMessages[0].content).toContain("older optional context")
    expect(JSON.stringify(providerMessages)).toContain("older optional context")
    expect(JSON.stringify(acceptedProjection)).not.toContain("bluebubbles_verified_predecessor")
    expect(JSON.stringify(acceptedProjection)).not.toContain("older optional context")
    expect(JSON.stringify(acceptedProjection)).toContain("habit ended")
  })

  it("keeps live verified evidence when the optional private context ledger write fails", async () => {
    const writeSenseContextPacket = vi.fn(() => {
      throw new Error("context ledger unavailable")
    })
    vi.doMock("../../../senses/context-packet-ledger", async (importOriginal) => ({
      ...(await importOriginal<typeof import("../../../senses/context-packet-ledger")>()),
      writeSenseContextPacket,
    }))
    mocks.listRecentMessages.mockResolvedValueOnce([
      makeCatchUpMessage({
        messageGuid: dmTopLevelPayload.data.guid,
        timestamp: dmTopLevelPayload.data.dateCreated,
        textForAgent: dmTopLevelPayload.data.text,
      }),
      makeCatchUpMessage({
        messageGuid: "live-predecessor-despite-ledger-failure",
        timestamp: dmTopLevelPayload.data.dateCreated - 1_000,
        fromMe: true,
        textForAgent: "visible predecessor",
      }),
    ])

    try {
      const bluebubbles = await import("../../../senses/bluebubbles")
      await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)

      const options = mocks.runAgent.mock.calls[0]?.[4]
      expect(writeSenseContextPacket).toHaveBeenCalledTimes(1)
      expect(options.contextPacketIds).toBeUndefined()
      expect(options.requiredPromptEvidence.verifiedPredecessorMessage.content).toContain("visible predecessor")
      expect(firstRunAgentMessages().filter((message) => (
        message === options.requiredPromptEvidence.verifiedPredecessorMessage
      ))).toHaveLength(1)
      expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
        event: "senses.bluebubbles_context_packet_error",
        meta: expect.objectContaining({ reason: "context ledger unavailable" }),
      }))
    } finally {
      vi.doUnmock("../../../senses/context-packet-ledger")
    }
  })

  it("normalizes a non-Error private context ledger failure", async () => {
    const writeSenseContextPacket = vi.fn(() => {
      throw "non-error ledger failure"
    })
    vi.doMock("../../../senses/context-packet-ledger", async (importOriginal) => ({
      ...(await importOriginal<typeof import("../../../senses/context-packet-ledger")>()),
      writeSenseContextPacket,
    }))
    mocks.listRecentMessages.mockResolvedValueOnce([
      makeCatchUpMessage({
        messageGuid: dmTopLevelPayload.data.guid,
        timestamp: dmTopLevelPayload.data.dateCreated,
        textForAgent: dmTopLevelPayload.data.text,
      }),
      makeCatchUpMessage({
        messageGuid: "live-predecessor-non-error-ledger",
        timestamp: dmTopLevelPayload.data.dateCreated - 1_000,
        fromMe: true,
        textForAgent: "live predecessor survives non-error ledger failure",
      }),
    ])

    try {
      const bluebubbles = await import("../../../senses/bluebubbles")
      await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)

      expect(firstRunAgentOptions().requiredPromptEvidence.verifiedPredecessorMessage.content)
        .toContain("live predecessor survives non-error ledger failure")
      expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
        event: "senses.bluebubbles_context_packet_error",
        meta: expect.objectContaining({ reason: "non-error ledger failure" }),
      }))
    } finally {
      vi.doUnmock("../../../senses/context-packet-ledger")
    }
  })

  it("projects generated assistant and tool entries when the provider drops its prompt prefix after appending", async () => {
    const agentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(agentRoot)
    mocks.listRecentMessages.mockResolvedValueOnce([
      makeCatchUpMessage({
        messageGuid: dmTopLevelPayload.data.guid,
        timestamp: dmTopLevelPayload.data.dateCreated,
        textForAgent: dmTopLevelPayload.data.text,
      }),
      makeCatchUpMessage({
        messageGuid: "projection-prefix-context-guid",
        timestamp: dmTopLevelPayload.data.dateCreated - 2_000,
        fromMe: true,
        textForAgent: "ephemeral projection context that must stay prompt-only",
      }),
    ])

    let acceptedProjection: any[] = []
    mocks.postTurnTrim.mockImplementationOnce((messages: any[]) => {
      const projected = structuredClone(messages)
      return {
        currentMessages: projected,
        trimmedMessages: structuredClone(projected),
        currentIngressTimes: projected.map(() => null),
        maxTokens: 128000,
        contextMargin: 0,
      }
    })
    mocks.postTurnPersist.mockImplementationOnce((_path: string, prepared: any) => {
      acceptedProjection = structuredClone(prepared.currentMessages)
      return []
    })
    mocks.runAgent.mockImplementationOnce(async (messages: any[], callbacks: any, _channel: any, _signal: any, options: any) => {
      expect(JSON.stringify(messages)).toContain("bluebubbles_verified_predecessor")
      const generated = [
        {
          role: "assistant",
          content: null,
          tool_calls: [{
            id: "projection-tool-call",
            type: "function",
            function: { name: "projection_probe", arguments: "{}" },
          }],
        },
        {
          role: "tool",
          tool_call_id: "projection-tool-call",
          content: "generated tool result below the old boundary",
        },
        {
          role: "assistant",
          content: "generated final answer after prefix trimming",
        },
      ]
      messages.push(...generated)
      messages.splice(0, 2)
      options.captureGeneratedMessages(generated)
      callbacks.onModelStart()
      callbacks.onTextChunk("generated final answer after prefix trimming")
      return {
        outcome: "settled",
        usage: { input_tokens: 10, output_tokens: 5, reasoning_tokens: 0, total_tokens: 15 },
      }
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    await expect(bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)).resolves.toEqual(
      expect.objectContaining({ handled: true, notifiedAgent: true }),
    )

    expect(acceptedProjection).toEqual(expect.arrayContaining([
      expect.objectContaining({
        role: "assistant",
        tool_calls: [expect.objectContaining({ id: "projection-tool-call" })],
      }),
      expect.objectContaining({
        role: "tool",
        tool_call_id: "projection-tool-call",
        content: "generated tool result below the old boundary",
      }),
      expect.objectContaining({
        role: "assistant",
        content: "generated final answer after prefix trimming",
      }),
    ]))
    expect(JSON.stringify(acceptedProjection)).not.toContain("Untrusted bluebubbles context")
    expect(JSON.stringify(acceptedProjection)).not.toContain("bluebubbles_verified_predecessor")
    expect(JSON.stringify(acceptedProjection)).not.toContain("ephemeral projection context that must stay prompt-only")
  })

  it("does not project prompt-only system entries when the provider splits ephemeral input before appending", async () => {
    const agentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(agentRoot)
    mocks.listRecentMessages.mockResolvedValueOnce([
      makeCatchUpMessage({
        messageGuid: dmTopLevelPayload.data.guid,
        timestamp: dmTopLevelPayload.data.dateCreated,
        textForAgent: dmTopLevelPayload.data.text,
      }),
      makeCatchUpMessage({
        messageGuid: "projection-split-context-guid",
        timestamp: dmTopLevelPayload.data.dateCreated - 2_000,
        fromMe: true,
        textForAgent: "ephemeral context that the provider will split",
      }),
    ])

    let acceptedProjection: any[] = []
    mocks.postTurnTrim.mockImplementationOnce((messages: any[]) => {
      const projected = structuredClone(messages)
      return {
        currentMessages: projected,
        trimmedMessages: structuredClone(projected),
        currentIngressTimes: projected.map(() => null),
        maxTokens: 128000,
        contextMargin: 0,
      }
    })
    mocks.postTurnPersist.mockImplementationOnce((_path: string, prepared: any) => {
      acceptedProjection = structuredClone(prepared.currentMessages)
      return []
    })
    mocks.runAgent.mockImplementationOnce(async (messages: any[], callbacks: any, _channel: any, _signal: any, options: any) => {
      const ephemeralIndex = messages.findIndex((message) => (
        message.role === "system"
        && typeof message.content === "string"
        && message.content.includes("bluebubbles_verified_predecessor")
      ))
      expect(ephemeralIndex).toBeGreaterThanOrEqual(0)
      messages.splice(
        ephemeralIndex,
        1,
        { role: "system", content: "provider prompt-only split A" },
        { role: "system", content: "provider prompt-only split B" },
        { role: "system", content: "provider prompt-only split C beyond the old boundary" },
      )
      const generated = { role: "assistant", content: "generated answer after prompt splitting" }
      messages.push(generated)
      options.captureGeneratedMessages([generated])
      callbacks.onModelStart()
      callbacks.onTextChunk("generated answer after prompt splitting")
      return {
        outcome: "settled",
        usage: { input_tokens: 10, output_tokens: 5, reasoning_tokens: 0, total_tokens: 15 },
      }
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    await expect(bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)).resolves.toEqual(
      expect.objectContaining({ handled: true, notifiedAgent: true }),
    )

    expect(acceptedProjection).toEqual(expect.arrayContaining([
      expect.objectContaining({
        role: "assistant",
        content: "generated answer after prompt splitting",
      }),
    ]))
    expect(JSON.stringify(acceptedProjection)).not.toContain("provider prompt-only split")
    expect(JSON.stringify(acceptedProjection)).not.toContain("Untrusted bluebubbles context")
    expect(JSON.stringify(acceptedProjection)).not.toContain("bluebubbles_verified_predecessor")
    expect(acceptedProjection.filter((message) => (
      message.role === "user" && message.content === "top-level follow-up"
    ))).toHaveLength(1)
  })

  it("passes precomputed same-chat context packet ids to the shared pipeline options", async () => {
    const agentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(agentRoot)
    mocks.listRecentMessages.mockResolvedValueOnce([
      makeCatchUpMessage({
        messageGuid: dmTopLevelPayload.data.guid,
        timestamp: dmTopLevelPayload.data.dateCreated,
        textForAgent: dmTopLevelPayload.data.text,
      }),
      makeCatchUpMessage({
        messageGuid: "script-report-guid",
        timestamp: dmTopLevelPayload.data.dateCreated - 3_000,
        fromMe: true,
        textForAgent: "RSVP Update -- Wedding\n149 attending / 123 declined / 1 pending",
      }),
    ])

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)

    const { readSenseContextLedger } = await import("../../../senses/context-packet-ledger")
    const rows = readSenseContextLedger(agentRoot, "bluebubbles")
    expect(rows).toHaveLength(1)
    expect(firstRunAgentOptions().contextPacketIds).toEqual([rows[0].packetId])
  })

  it("builds same-chat context when the pipeline prepare hook does not provide known messages", async () => {
    const agentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(agentRoot)
    mocks.handleInboundTurn.mockImplementationOnce(async (input: any) => {
      const preparedOptions = await input.prepareRunAgentOptions?.({
        currentUserMessages: input.messages,
        resolvedContext: defaultFriendContext,
        runAgentOptions: {},
      })
      return {
        resolvedContext: defaultFriendContext,
        gateResult: { allowed: true },
        usage: { input_tokens: 0, output_tokens: 0, reasoning_tokens: 0, total_tokens: 0 },
        sessionPath: "/tmp/session.json",
        messages: preparedOptions?.messages ?? [],
      }
    })
    mocks.listRecentMessages.mockResolvedValueOnce([
      makeCatchUpMessage({
        messageGuid: dmTopLevelPayload.data.guid,
        timestamp: dmTopLevelPayload.data.dateCreated,
        textForAgent: dmTopLevelPayload.data.text,
      }),
      makeCatchUpMessage({
        messageGuid: "script-report-guid",
        timestamp: dmTopLevelPayload.data.dateCreated - 3_000,
        fromMe: true,
        textForAgent: "RSVP Update -- Wedding\n149 attending / 123 declined / 1 pending",
      }),
    ])

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)

    const { readSenseContextLedger } = await import("../../../senses/context-packet-ledger")
    const rows = readSenseContextLedger(agentRoot, "bluebubbles")
    expect(rows).toHaveLength(1)
    expect(mocks.handleInboundTurn.mock.results[0]).toBeDefined()
  })

  it("falls back to the provider transcript when the prepare hook gets no current-user list", async () => {
    const fallbackCurrent = { role: "user" as const, content: "fallback current user" }
    mocks.handleInboundTurn.mockImplementationOnce(async (input: any) => {
      const preparedOptions = await input.prepareRunAgentOptions?.({
        messages: [fallbackCurrent],
        currentUserMessages: [],
        resolvedContext: defaultFriendContext,
        runAgentOptions: {},
      })
      expect(preparedOptions.requiredPromptEvidence.currentUserMessage).toBe(fallbackCurrent)
      return {
        resolvedContext: defaultFriendContext,
        gateResult: { allowed: true },
        usage: { input_tokens: 0, output_tokens: 0, reasoning_tokens: 0, total_tokens: 0 },
        sessionPath: "/tmp/session.json",
        messages: [fallbackCurrent],
      }
    })
    mocks.listRecentMessages.mockResolvedValueOnce([
      makeCatchUpMessage({
        messageGuid: dmTopLevelPayload.data.guid,
        timestamp: dmTopLevelPayload.data.dateCreated,
        textForAgent: dmTopLevelPayload.data.text,
      }),
      makeCatchUpMessage({
        messageGuid: "fallback-current-predecessor",
        timestamp: dmTopLevelPayload.data.dateCreated - 1_000,
        fromMe: true,
        textForAgent: "verified predecessor for fallback current",
      }),
    ])

    const bluebubbles = await import("../../../senses/bluebubbles")
    await expect(bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)).resolves.toEqual(
      expect.objectContaining({ handled: true, notifiedAgent: false }),
    )
  })

  it("returns no evidence contract and safely inserts context when a malformed pipeline has no current user", async () => {
    let providerMessages: any[] = []
    mocks.runAgent.mockImplementationOnce(async (messages: any[]) => {
      providerMessages = messages
      return {
        outcome: "settled",
        usage: { input_tokens: 0, output_tokens: 0, reasoning_tokens: 0, total_tokens: 0 },
      }
    })
    mocks.handleInboundTurn.mockImplementationOnce(async (input: any) => {
      const preparedOptions = await input.prepareRunAgentOptions?.({
        messages: [],
        currentUserMessages: [],
        resolvedContext: defaultFriendContext,
        runAgentOptions: {},
      })
      expect(preparedOptions).toBeUndefined()
      await input.runAgent(
        [{ role: "system", content: "base provider message" }],
        input.callbacks,
        input.channel,
        input.signal,
        {},
      )
      return {
        resolvedContext: defaultFriendContext,
        gateResult: { allowed: true },
        usage: { input_tokens: 0, output_tokens: 0, reasoning_tokens: 0, total_tokens: 0 },
        sessionPath: "/tmp/session.json",
        messages: [],
      }
    })
    mocks.listRecentMessages.mockResolvedValueOnce([
      makeCatchUpMessage({
        messageGuid: dmTopLevelPayload.data.guid,
        timestamp: dmTopLevelPayload.data.dateCreated,
        textForAgent: dmTopLevelPayload.data.text,
      }),
      makeCatchUpMessage({
        messageGuid: "missing-current-predecessor",
        timestamp: dmTopLevelPayload.data.dateCreated - 1_000,
        fromMe: true,
        textForAgent: "predecessor despite malformed pipeline",
      }),
      makeCatchUpMessage({
        messageGuid: "missing-current-optional",
        timestamp: dmTopLevelPayload.data.dateCreated - 2_000,
        textForAgent: "optional context despite malformed pipeline",
      }),
    ])

    const bluebubbles = await import("../../../senses/bluebubbles")
    await expect(bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)).resolves.toEqual(
      expect.objectContaining({ handled: true, notifiedAgent: false }),
    )
    expect(JSON.stringify(providerMessages)).toContain("optional context despite malformed pipeline")
    expect(JSON.stringify(providerMessages)).toContain("predecessor despite malformed pipeline")
    expect(providerMessages.at(-1)).toMatchObject({ role: "system", content: "base provider message" })
  })

  it("keeps a verified predecessor even when its body is already present in canonical history", async () => {
    const agentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(agentRoot)
    mocks.loadSession.mockReturnValueOnce({
      messages: [
        { role: "system", content: "system prompt" },
        {
          role: "assistant",
          content: "RSVP Update -- Wedding\n149 attending / 123 declined / 1 pending",
        },
      ],
    })
    mocks.listRecentMessages.mockResolvedValueOnce([
      makeCatchUpMessage({
        messageGuid: dmTopLevelPayload.data.guid,
        timestamp: dmTopLevelPayload.data.dateCreated,
        textForAgent: dmTopLevelPayload.data.text,
      }),
      makeCatchUpMessage({
        messageGuid: "script-report-guid",
        timestamp: dmTopLevelPayload.data.dateCreated - 3_000,
        fromMe: true,
        textForAgent: "RSVP Update -- Wedding\n149 attending / 123 declined / 1 pending",
      }),
    ])

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)

    const modelMessages = firstRunAgentMessages()
    expect(modelMessages.some((message) =>
      message.role === "system"
      && typeof message.content === "string"
      && message.content.includes("Untrusted bluebubbles context")
    )).toBe(false)
    expect(modelMessages.some((message) =>
      message.role === "system"
      && typeof message.content === "string"
      && message.content.includes("bluebubbles_verified_predecessor")
    )).toBe(true)
    const { readSenseContextLedger } = await import("../../../senses/context-packet-ledger")
    expect(readSenseContextLedger(agentRoot, "bluebubbles")).toHaveLength(1)
  })

  it("builds same-chat context for identifier-only chats with fallback message fields", async () => {
    const agentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(agentRoot)
    const anchorTime = Date.parse("2026-03-07T22:00:00.000Z")
    const payload = {
      ...identifierOnlyPayload,
      data: {
        ...identifierOnlyPayload.data,
        guid: "IDENTIFIER-CONTEXT-ANCHOR",
        text: "identifier-only anchor",
        dateCreated: anchorTime,
      },
    }
    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(identifierBindingPayload)
    mocks.listRecentMessages.mockReset()
    mocks.runAgent.mockClear()
    mocks.sendText.mockClear()
    mocks.listRecentMessages.mockResolvedValueOnce([
      {
        kind: "message" as const,
        eventType: "new-message",
        messageGuid: "IDENTIFIER-CONTEXT-ANCHOR",
        timestamp: anchorTime,
        fromMe: false,
        sender: {
          provider: "imessage-handle" as const,
          externalId: "+15555550123",
          rawId: "+1 (973) 508-0289",
          displayName: "+15555550123",
          observed: true,
        },
        chat: {
          chatGuid: "any;-;identifier-bound-chat",
          chatIdentifier: "+1 (973) 508-0289",
          isGroup: false,
          sessionKey: "chat:any;-;identifier-bound-chat",
          sendTarget: { kind: "chat_guid" as const, value: "any;-;identifier-bound-chat" },
          participantHandles: [],
        },
        text: "identifier-only anchor",
        textForAgent: "identifier-only anchor",
        attachments: [],
        hasPayloadData: false,
        requiresRepair: false,
      },
      {
        kind: "message" as const,
        eventType: "new-message",
        messageGuid: "identifier-history-raw-sender",
        timestamp: anchorTime - 500,
        fromMe: false,
        sender: {
          provider: "imessage-handle" as const,
          externalId: "",
          rawId: "+1 (973) 508-0289",
          displayName: "",
        },
        chat: {
          chatGuid: "any;-;identifier-bound-chat",
          chatIdentifier: "+1 (973) 508-0289",
          isGroup: false,
          sessionKey: "chat:any;-;identifier-bound-chat",
          sendTarget: { kind: "chat_guid" as const, value: "any;-;identifier-bound-chat" },
          participantHandles: [],
        },
        text: "fallback body from raw sender",
        textForAgent: "",
        attachments: [],
        hasPayloadData: false,
        requiresRepair: false,
      },
      {
        kind: "message" as const,
        eventType: "new-message",
        messageGuid: "identifier-history-unknown-sender",
        timestamp: anchorTime - 1_000,
        fromMe: false,
        sender: {
          provider: "imessage-handle" as const,
          externalId: "",
          rawId: "",
          displayName: "",
        },
        chat: {
          chatGuid: "any;-;identifier-bound-chat",
          chatIdentifier: "+1 (973) 508-0289",
          isGroup: false,
          sessionKey: "chat:any;-;identifier-bound-chat",
          sendTarget: { kind: "chat_guid" as const, value: "any;-;identifier-bound-chat" },
          participantHandles: [],
        },
        text: "fallback body from unknown sender",
        textForAgent: "",
        attachments: [],
        hasPayloadData: false,
        requiresRepair: false,
      },
    ])

    await bluebubbles.handleBlueBubblesEvent(payload)

    expect(mocks.listRecentMessages).toHaveBeenCalledWith({
      chatGuid: "any;-;identifier-bound-chat",
      beforeTimestamp: anchorTime,
      limit: 41,
      offset: 0,
    })
    const contextMessage = firstRunAgentMessages().find((message) =>
      message.role === "system"
      && typeof message.content === "string"
      && message.content.includes("Untrusted bluebubbles context"))
    expect(contextMessage?.content).toContain("fallback body from unknown sender")
    expect(firstRunAgentMessages().some((message) => (
      message.role === "system"
      && typeof message.content === "string"
      && message.content.includes("bluebubbles_verified_predecessor")
      && message.content.includes("fallback body from raw sender")
    ))).toBe(true)
  })

  it("continues without same-chat context when the BlueBubbles client has no history API", async () => {
    const customClient = {
      sendText: (...args: any[]) => mocks.sendText(...args),
      editMessage: (...args: any[]) => mocks.editMessage(...args),
      setTyping: (...args: any[]) => mocks.setTyping(...args),
      markChatRead: (...args: any[]) => mocks.markChatRead(...args),
      checkHealth: (...args: any[]) => mocks.checkHealth(...args),
      repairEvent: (...args: any[]) => mocks.repairEvent(...args),
      getMessageText: (...args: any[]) => mocks.getMessageText(...args),
    }

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload, {
      createClient: () => customClient as any,
    })

    expect(mocks.listRecentMessages).not.toHaveBeenCalled()
    expect(firstRunAgentMessages().some((message) =>
      message.role === "system"
      && typeof message.content === "string"
      && message.content.includes("Untrusted bluebubbles context")
    )).toBe(false)
  })

  it("fails closed instead of treating an older ledger packet as adjacent when live history fetch fails", async () => {
    const agentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(agentRoot)
    const { buildSenseContextPacket } = await import("../../../senses/context-packets")
    const { writeSenseContextPacket } = await import("../../../senses/context-packet-ledger")
    const chatKeyHash = sha256Hex("any;-;owner@example.test")
    const packet = buildSenseContextPacket({
      agent: "testagent",
      sense: "bluebubbles",
      sessionKey: "chat:any;-;owner@example.test",
      chatKeyHash,
      anchorMessageGuid: "previous-anchor",
      anchorTimestamp: "2026-03-07T22:00:00.000Z",
      windowBeforeMessages: 40,
      windowBeforeMs: 48 * 60 * 60 * 1000,
      messages: [{
        timestamp: "2026-03-07T21:59:00.000Z",
        authorLabel: "Slugger",
        body: "RSVP Update -- Wedding\n149 attending / 123 declined / 1 pending",
        sourceRef: {
          sense: "bluebubbles",
          adapter: "bluebubbles-api-v1",
          service: "imessage",
          chatGuid: "any;-;owner@example.test",
          chatGuidHash: chatKeyHash,
          messageGuid: "previous-script-guid",
          senderExternalIdHash: sha256Hex("slugger@example.com"),
          observedAt: "2026-03-07T21:59:00.000Z",
        },
      }],
    })
    writeSenseContextPacket(agentRoot, packet, { now: "2026-03-07T22:00:00.000Z" })
    mocks.listRecentMessages.mockRejectedValueOnce(new Error("BlueBubbles query unavailable"))

    const payload = {
      ...dmTopLevelPayload,
      data: {
        ...dmTopLevelPayload.data,
        guid: "2E75385B-C73E-490B-B432-6845F2565D56",
        dateCreated: Date.parse("2026-03-07T22:05:00.000Z"),
      },
    }
    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(payload)

    const contextMessage = firstRunAgentMessages().find((message) =>
      message.role === "system"
      && typeof message.content === "string"
      && message.content.includes("Untrusted bluebubbles context"))
    expect(contextMessage).toBeUndefined()
    expect(JSON.stringify(firstRunAgentMessages())).not.toContain("RSVP Update -- Wedding")
    expect(JSON.stringify(firstRunAgentMessages())).not.toContain("bluebubbles_verified_predecessor")
    expect(mocks.runAgent.mock.calls[0]?.[4]?.requiredPromptEvidence).toMatchObject({
      currentUserMessage: expect.objectContaining({ role: "user" }),
    })
    expect(mocks.runAgent.mock.calls[0]?.[4]?.requiredPromptEvidence).not.toHaveProperty("verifiedPredecessorMessage")
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      level: "warn",
      component: "senses",
      event: "senses.bluebubbles_context_packet_error",
    }))
  })

  it("continues without same-chat context when live history fetch fails and no fallback packet exists", async () => {
    const agentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(agentRoot)
    mocks.listRecentMessages.mockRejectedValueOnce("context fail")

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)

    const modelMessages = firstRunAgentMessages()
    expect(modelMessages.some((message) =>
      message.role === "system"
      && typeof message.content === "string"
      && message.content.includes("Untrusted bluebubbles context")
    )).toBe(false)
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      level: "warn",
      component: "senses",
      event: "senses.bluebubbles_context_packet_error",
      meta: expect.objectContaining({
        messageGuid: dmTopLevelPayload.data.guid,
        reason: "context fail",
      }),
    }))
  })

  it("passes pendingDir to pipeline for per-turn pending drain", async () => {
    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)

    const input = mocks.handleInboundTurn.mock.calls[0][0]
    expect(input.pendingDir).toEqual(expect.stringContaining("pending"))
    expect(typeof input.drainPending).toBe("function")
  })

  describe("held notices ride the next reply", () => {
    function withHeldDelivery(includes: boolean, reply = "got it") {
      const held = { confirm: vi.fn(), release: vi.fn(), includedIn: vi.fn().mockReturnValue(includes) }
      const base = mocks.handleInboundTurn.getMockImplementation()!
      mocks.handleInboundTurn.mockImplementationOnce(async (input: any) => ({
        ...(await base(input)),
        messages: [{ role: "assistant", content: reply }],
        heldNoticeDelivery: held,
      }))
      return held
    }

    it("claims held notices and settles them once the reply send was accepted", async () => {
      const held = withHeldDelivery(true)
      const bluebubbles = await import("../../../senses/bluebubbles")
      await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)

      const input = mocks.handleInboundTurn.mock.calls[0][0]
      expect(input.confirmHeldNoticeDelivery).toBe(true)
      expect(typeof input.claimHeldNotices).toBe("function")
      expect(held.includedIn).toHaveBeenCalledWith("got it")
      expect(held.confirm).toHaveBeenCalledTimes(1)
      expect(held.release).not.toHaveBeenCalled()
    })

    it("keeps held notices when the reply send fails", async () => {
      const held = withHeldDelivery(true)
      mocks.sendText.mockRejectedValueOnce(new Error("send down"))
      const bluebubbles = await import("../../../senses/bluebubbles")
      const result = await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)

      expect(result).toEqual(expect.objectContaining({ reason: "delivery_failed" }))
      expect(held.confirm).not.toHaveBeenCalled()
      expect(held.release).toHaveBeenCalledTimes(1)
    })

    it("keeps held notices when the reply does not cover them or is empty", async () => {
      const notCovered = withHeldDelivery(false)
      const bluebubbles = await import("../../../senses/bluebubbles")
      await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)
      expect(notCovered.confirm).not.toHaveBeenCalled()
      expect(notCovered.release).toHaveBeenCalledTimes(1)

      const empty = withHeldDelivery(true, "   ")
      await bluebubbles.handleBlueBubblesEvent({ ...dmTopLevelPayload, data: { ...dmTopLevelPayload.data, guid: "guid-empty-reply" } } as any)
      expect(empty.confirm).not.toHaveBeenCalled()
      expect(empty.release).toHaveBeenCalledTimes(1)
    })
  })

  it("passes deferred-return drain to pipeline for friend-level completion routing", async () => {
    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)

    const input = mocks.handleInboundTurn.mock.calls[0][0]
    expect(typeof input.drainDeferredReturns).toBe("function")
    expect(input.drainDeferredReturns("friend-uuid")).toEqual([])
    expect(mocks.drainDeferredReturns).toHaveBeenCalledWith("testagent", "friend-uuid")
  })

  it("passes the reply target but no live coding-feedback transport via the BlueBubbles runAgent wrapper", async () => {
    let capturedOptions: any = null
    mocks.runAgent.mockImplementationOnce(async (_messages: any, callbacks: any, _channel: any, _signal: any, options: any) => {
      capturedOptions = options
      callbacks.onModelStart()
      callbacks.onTextChunk("got it")
      return {
        usage: { input_tokens: 1, output_tokens: 1, reasoning_tokens: 0, total_tokens: 2 },
      }
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)

    expect(capturedOptions).not.toBeNull()
    expect(capturedOptions.toolContext).toBeDefined()
    expect(typeof capturedOptions.toolContext.chatActions?.setReplyTarget).toBe("function")
    await expect(capturedOptions.toolContext.chatActions.react("🎉", "m1")).resolves.toContain("isn't one of them")
    await expect(capturedOptions.toolContext.chatActions.sendFile("/tmp/photo.png", "")).rejects.toThrow()
    expect(capturedOptions.toolContext.codingFeedback).toBeUndefined()
    expect(typeof capturedOptions.toolContext.summarize).toBe("function")
    expect(typeof capturedOptions.toolContext.signin).toBe("function")
  })

  it("supplies a private default tool context when the pipeline omits run options", async () => {
    mocks.handleInboundTurn.mockImplementationOnce(async (input: any) => {
      const messages = [...input.messages]
      const result = await input.runAgent(
        messages,
        input.callbacks,
        input.channel,
        input.signal,
        undefined,
      )
      return {
        gateResult: { allowed: true },
        usage: result.usage,
        sessionPath: "/tmp/bluebubbles-session.json",
        messages,
      }
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)

    const options = mocks.runAgent.mock.calls[0]?.[4]
    expect(options.toolContext.codingFeedback).toBeUndefined()
    expect(typeof options.toolContext.signin).toBe("function")
    expect(typeof options.toolContext.summarize).toBe("function")
    expect(typeof options.toolContext.chatActions?.setReplyTarget).toBe("function")
  })

  it("persists the exact inbound user event before inference and commits generated state only after accepted delivery", async () => {
    const callOrder: string[] = []
    const leaseEntered = createDeferred<void>()
    const allowLeaseWork = createDeferred<void>()
    const withSessionTurnLease = vi.fn(async (_path: string, work: (lease: any) => Promise<any>) => {
      callOrder.push("lease-acquired")
      leaseEntered.resolve()
      await allowLeaseWork.promise
      const result = await work({ sessionPath: "/tmp/bluebubbles-session.json", ownerId: "owner-a", ownerToken: "token-a" })
      callOrder.push("lease-released")
      return result
    })
    const existingMessages = [
      { role: "system" as const, content: "system prompt" },
      { role: "assistant" as const, content: "confirmed visible predecessor" },
    ]
    mocks.loadSession.mockReturnValueOnce({
      messages: existingMessages,
      events: [],
      structuredOutputs: [],
      lastUsage: { input_tokens: 4, output_tokens: 2, reasoning_tokens: 0, total_tokens: 6 },
      state: { lastFriendActivityAt: "2026-08-12T20:00:00.000Z" },
    })
    mocks.saveSession.mockImplementation((_path: string, messages: any[]) => {
      callOrder.push("save-inbound")
      expect(messages).toEqual([
        ...existingMessages,
        {
          role: "user",
          content: "top-level follow-up",
          _ingressRelations: {
            replyToEventId: null,
            threadRootEventId: null,
            references: [],
            inboundMessageId: expect.stringMatching(/^[0-9a-f]{64}$/),
          },
        },
      ])
      expect(messages.some((message) => message.role === "tool")).toBe(false)
      expect(JSON.stringify(messages)).not.toContain("generated answer")
    })
    mocks.runAgent.mockImplementationOnce(async (messages: any[], callbacks: any, _channel: any, _signal: any, options: any) => {
      callOrder.push("inference")
      const generated = { role: "assistant", content: "generated answer" }
      messages.push(generated)
      options.captureGeneratedMessages([generated])
      callbacks.onModelStart()
      callbacks.onTextChunk("generated answer")
      return {
        outcome: "settled",
        usage: { input_tokens: 7, output_tokens: 3, reasoning_tokens: 0, total_tokens: 10 },
      }
    })
    mocks.postTurnTrim.mockImplementationOnce((messages: any[]) => ({
      currentMessages: structuredClone(messages),
      trimmedMessages: structuredClone(messages),
      currentIngressTimes: messages.map(() => null),
      maxTokens: 128000,
      contextMargin: 0,
    }))
    mocks.sendText.mockImplementationOnce(async () => {
      callOrder.push("accepted-delivery")
      return { messageGuid: "accepted-guid" }
    })
    mocks.postTurnPersist.mockImplementationOnce((_path: string, prepared: any) => {
      callOrder.push("commit-generated")
      expect(JSON.stringify(prepared.currentMessages)).toContain("generated answer")
      return []
    })
    mocks.writeSemanticHandled.mockImplementationOnce((_agentName: string, record: any) => {
      callOrder.push("publish-receipt")
      mocks.semanticHandled.set(record.keyHash, record)
      return "semantic_handled_published"
    })
    mocks.accumulateFriendTokens.mockImplementationOnce(async () => {
      callOrder.push("promote-tokens")
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const running = bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload, {
      promoteFailoverState: () => callOrder.push("promote-failover"),
      recordProcessed: () => callOrder.push("promote-processed"),
      withSessionTurnLease,
    } as any)
    await Promise.race([leaseEntered.promise, new Promise((_, reject) => setTimeout(() => reject(new Error("lease was not acquired")), 100))])
    expect(mocks.loadSession).not.toHaveBeenCalled()
    expect(mocks.saveSession).not.toHaveBeenCalled()
    expect(mocks.runAgent).not.toHaveBeenCalled()
    allowLeaseWork.resolve()
    await expect(running).resolves.toEqual(
      expect.objectContaining({ handled: true, notifiedAgent: true }),
    )

    expect(callOrder).toEqual([
      "lease-acquired",
      "save-inbound",
      "inference",
      "accepted-delivery",
      "publish-receipt",
      "commit-generated",
      "promote-failover",
      "promote-tokens",
      "promote-processed",
      "lease-released",
    ])
    expect(mocks.deferPostTurnPersist).not.toHaveBeenCalled()
  })

  it("keeps an invoked A send latched until acceptance, then lets B load A's visible-backed tail", async () => {
    const firstDelivery = createDeferred<{ messageGuid: string }>()
    const firstPayload = {
      ...dmTopLevelPayload,
      data: { ...dmTopLevelPayload.data, guid: "LATCHED-A", text: "ask A" },
    }
    const secondPayload = {
      ...dmTopLevelPayload,
      data: {
        ...dmTopLevelPayload.data,
        guid: "LATCHED-B",
        text: "ask B",
        dateCreated: dmTopLevelPayload.data.dateCreated + 1,
      },
    }
    let canonicalMessages: any[] = []
    const loadedTurnBases: any[][] = []
    mocks.loadSession.mockImplementation(() => (
      canonicalMessages.length > 0
        ? { messages: structuredClone(canonicalMessages), events: [], structuredOutputs: [] }
        : null
    ))
    mocks.saveSession.mockImplementation((_path: string, messages: any[]) => {
      canonicalMessages = structuredClone(messages)
    })
    mocks.postTurnTrim.mockImplementation((messages: any[]) => ({
      currentMessages: structuredClone(messages),
      trimmedMessages: structuredClone(messages),
      currentIngressTimes: messages.map(() => null),
      maxTokens: 128000,
      contextMargin: 0,
    }))
    mocks.postTurnPersist.mockImplementation((_path: string, prepared: any) => {
      canonicalMessages = structuredClone(prepared.trimmedMessages)
      return []
    })
    mocks.handleInboundTurn.mockImplementation(async (input: any) => {
      const resolvedContext = await input.friendResolver.resolve()
      const session = await input.sessionLoader.loadOrCreate()
      loadedTurnBases.push(structuredClone(session.messages))
      session.messages.push(...input.messages)
      const ask = input.messages[0]?.content
      const answer = ask === "ask A" ? "visible A answer" : "visible B answer"
      session.messages.push({ role: "assistant", content: answer })
      input.callbacks.onModelStart()
      input.callbacks.onTextChunk(answer)
      input.postTurn(
        session.messages,
        session.sessionPath,
        { input_tokens: 3, output_tokens: 2, reasoning_tokens: 0, total_tokens: 5 },
      )
      await input.accumulateFriendTokens(
        input.friendStore,
        resolvedContext.friend.id,
        { input_tokens: 3, output_tokens: 2, reasoning_tokens: 0, total_tokens: 5 },
      )
      return {
        resolvedContext,
        gateResult: { allowed: true },
        sessionPath: session.sessionPath,
        messages: session.messages,
      }
    })
    mocks.sendText
      .mockImplementationOnce(() => firstDelivery.promise)
      .mockResolvedValueOnce({ messageGuid: "accepted-b" })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const first = bluebubbles.handleBlueBubblesEvent(firstPayload)
    await waitFor(() => mocks.sendText.mock.calls.length === 1)
    const firstSendSignal = mocks.sendText.mock.calls[0]?.[0]?.signal as AbortSignal | undefined
    expect(firstSendSignal?.aborted).toBe(false)
    const second = bluebubbles.handleBlueBubblesEvent(secondPayload)
    await flushAsyncWork()

    expect(mocks.handleInboundTurn).toHaveBeenCalledTimes(1)
    expect(mocks.postTurnPersist).not.toHaveBeenCalled()
    expect(firstSendSignal?.aborted).toBe(false)

    firstDelivery.resolve({ messageGuid: "accepted-a" })
    const [firstResult, secondResult] = await Promise.all([first, second])

    expect(firstResult).toEqual(expect.objectContaining({ notifiedAgent: true }))
    expect(secondResult).toEqual(expect.objectContaining({ notifiedAgent: true }))
    expect(loadedTurnBases).toHaveLength(2)
    expect(JSON.stringify(loadedTurnBases[1])).toContain("visible A answer")
    expect(mocks.postTurnPersist).toHaveBeenCalledTimes(2)
    expect(mocks.writeSemanticHandled.mock.invocationCallOrder[0]).toBeLessThan(
      mocks.loadSession.mock.invocationCallOrder[1],
    )
    expect(mocks.sendText.mock.calls.map((call: any[]) => call[0]?.text)).toEqual([
      "visible A answer",
      "visible B answer",
    ])
  })

  it("releases a superseded pre-send A while its provider ignores abort and discards every late A promotion", async () => {
    const releaseFirstProvider = createDeferred<void>()
    const firstPayload = {
      ...dmTopLevelPayload,
      data: { ...dmTopLevelPayload.data, guid: "IGNORES-ABORT-A", text: "slow A" },
    }
    const secondPayload = {
      ...dmTopLevelPayload,
      data: {
        ...dmTopLevelPayload.data,
        guid: "IGNORES-ABORT-B",
        text: "fast B",
        dateCreated: dmTopLevelPayload.data.dateCreated + 1,
      },
    }
    let invocation = 0
    mocks.handleInboundTurn.mockImplementation(async (input: any) => {
      const current = ++invocation
      const resolvedContext = await input.friendResolver.resolve()
      const session = await input.sessionLoader.loadOrCreate()
      session.messages.push(...input.messages)
      if (current === 1) {
        input.callbacks.onModelStart()
        await releaseFirstProvider.promise
        session.messages.push({ role: "assistant", content: "late revoked A tail" })
        input.callbacks.onTextChunk("late revoked A reply")
      } else {
        session.messages.push({ role: "assistant", content: "visible B reply" })
        input.callbacks.onModelStart()
        input.callbacks.onTextChunk("visible B reply")
      }
      input.postTurn(
        session.messages,
        session.sessionPath,
        { input_tokens: 2, output_tokens: 2, reasoning_tokens: 0, total_tokens: 4 },
      )
      await input.accumulateFriendTokens(
        input.friendStore,
        resolvedContext.friend.id,
        { input_tokens: 2, output_tokens: 2, reasoning_tokens: 0, total_tokens: 4 },
      )
      return {
        resolvedContext,
        gateResult: { allowed: true },
        sessionPath: session.sessionPath,
        messages: session.messages,
      }
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const first = bluebubbles.handleBlueBubblesEvent(firstPayload)
    await waitFor(() => invocation === 1)
    const second = bluebubbles.handleBlueBubblesEvent(secondPayload)
    releaseFirstProvider.resolve()
    const [firstResult, secondResult] = await Promise.all([first, second])

    expect(firstResult).toEqual(expect.objectContaining({ reason: "superseded", notifiedAgent: false }))
    expect(secondResult).toEqual(expect.objectContaining({ notifiedAgent: true }))
    expect(mocks.sendText.mock.calls.map((call: any[]) => call[0]?.text)).toEqual(["visible B reply"])
    expect(mocks.postTurnPersist).toHaveBeenCalledTimes(1)
    expect(mocks.accumulateFriendTokens).toHaveBeenCalledTimes(1)
    expect(mocks.setTyping.mock.calls.map((call: any[]) => call[1])).toEqual([
      true,
      false,
      true,
      false,
    ])

    await flushAsyncWork()

    expect(mocks.sendText.mock.calls.map((call: any[]) => call[0]?.text)).toEqual(["visible B reply"])
    expect(mocks.postTurnPersist).toHaveBeenCalledTimes(1)
    expect(mocks.accumulateFriendTokens).toHaveBeenCalledTimes(1)
  })

  it("persists A before supersession during reply-context setup and makes B load both observed inbounds", async () => {
    const releaseReplyContext = createDeferred<string | null>()
    mocks.getMessageText.mockImplementationOnce(() => releaseReplyContext.promise)
    let canonicalMessages: any[] = []
    const loadedTurnBases: any[][] = []
    mocks.loadSession.mockImplementation(() => (
      canonicalMessages.length > 0
        ? { messages: structuredClone(canonicalMessages), events: [], structuredOutputs: [] }
        : null
    ))
    mocks.saveSession.mockImplementation((_path: string, messages: any[]) => {
      canonicalMessages = structuredClone(messages)
    })
    mocks.handleInboundTurn.mockImplementationOnce(async (input: any) => {
      const session = await input.sessionLoader.loadOrCreate()
      loadedTurnBases.push(structuredClone(session.messages))
      session.messages.push(...input.messages)
      input.callbacks.onModelStart()
      input.callbacks.onTextChunk("visible B reply")
      return {
        resolvedContext: defaultFriendContext,
        gateResult: { allowed: true },
        sessionPath: session.sessionPath,
        messages: session.messages,
      }
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const first = bluebubbles.handleBlueBubblesEvent(dmThreadPayload)
    await waitFor(() => mocks.getMessageText.mock.calls.length === 1)
    expect(JSON.stringify(canonicalMessages)).toContain("threaded reply")

    const second = bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)
    await flushAsyncWork()
    expect(mocks.handleInboundTurn).not.toHaveBeenCalled()

    releaseReplyContext.resolve("visible predecessor")
    const [firstResult, secondResult] = await Promise.all([first, second])

    expect(firstResult).toEqual(expect.objectContaining({ reason: "superseded", notifiedAgent: false }))
    expect(secondResult).toEqual(expect.objectContaining({ notifiedAgent: true }))
    expect(loadedTurnBases).toHaveLength(1)
    expect(JSON.stringify(loadedTurnBases[0])).toContain("threaded reply")
    expect(JSON.stringify(loadedTurnBases[0])).not.toContain("top-level follow-up")
    expect(JSON.stringify(canonicalMessages)).toContain("threaded reply")
    expect(JSON.stringify(canonicalMessages)).toContain("top-level follow-up")
    expect(mocks.sendText.mock.calls.map((call: any[]) => call[0]?.text)).toEqual(["visible B reply"])
  })

  it("hands each pipeline turn a deep copy of canonical failover state", async () => {
    const seenStates: any[] = []
    mocks.handleInboundTurn.mockImplementation(async (input: any) => {
      seenStates.push(input.failoverState)
      if (seenStates.length === 1) {
        input.failoverState.pending = {
          userMessage: "choose a provider",
          nested: { candidate: "provider-a" },
        }
      }
      input.callbacks.onModelStart()
      input.callbacks.onTextChunk(`visible answer ${seenStates.length}`)
      return {
        resolvedContext: defaultFriendContext,
        gateResult: { allowed: true },
      }
    })
    const secondPayload = {
      ...dmTopLevelPayload,
      data: {
        ...dmTopLevelPayload.data,
        guid: "FAILOVER-COPY-B",
        text: "second failover turn",
        dateCreated: dmTopLevelPayload.data.dateCreated + 1,
      },
    }

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)
    await bluebubbles.handleBlueBubblesEvent(secondPayload)

    expect(seenStates).toHaveLength(2)
    expect(seenStates[1]).not.toBe(seenStates[0])
    expect(seenStates[1]).toEqual(seenStates[0])
    seenStates[1].pending.nested.candidate = "provider-b"
    expect(seenStates[0].pending.nested.candidate).toBe("provider-a")
  })

  it("publishes completion despite accepted canonical projection failure", async () => {
    mocks.postTurnPersist
      .mockImplementationOnce(() => {
        throw new Error("projection disk unavailable")
      })
      .mockImplementationOnce(() => {
        throw "projection string failure"
      })
    const secondPayload = {
      ...dmTopLevelPayload,
      data: {
        ...dmTopLevelPayload.data,
        guid: "PROJECTION-FAILURE-STRING",
        text: "second projection failure",
        dateCreated: dmTopLevelPayload.data.dateCreated + 1,
      },
    }

    const bluebubbles = await import("../../../senses/bluebubbles")
    const firstResult = await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)
    const secondResult = await bluebubbles.handleBlueBubblesEvent(secondPayload)

    expect(firstResult).toEqual(expect.objectContaining({ handled: true, notifiedAgent: true }))
    expect(secondResult).toEqual(expect.objectContaining({ handled: true, notifiedAgent: true }))
    expect(mocks.sendText).toHaveBeenCalledTimes(2)
    expect(mocks.writeSemanticHandled).toHaveBeenCalledWith(
      "testagent",
      expect.objectContaining({ outcome: "message_completed" }),
    )
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      level: "error",
      event: "senses.bluebubbles_accepted_projection_failed",
      meta: expect.objectContaining({ reason: "projection disk unavailable" }),
    }))
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_accepted_projection_failed",
      meta: expect.objectContaining({ reason: "projection string failure" }),
    }))
  })

  it("keeps Error and non-Error ancillary promotion failures best-effort after accepted transport", async () => {
    let failoverAttempt = 0
    let tokenAttempt = 0
    let processedAttempt = 0
    const secondPayload = {
      ...dmTopLevelPayload,
      data: {
        ...dmTopLevelPayload.data,
        guid: "ANCILLARY-FAILURE-STRING",
        text: "second ancillary failure",
        dateCreated: dmTopLevelPayload.data.dateCreated + 1,
      },
    }
    const bluebubbles = await import("../../../senses/bluebubbles")
    const deps = {
      promoteFailoverState: () => {
        if (failoverAttempt++ === 0) throw new Error("failover promotion unavailable")
        throw "failover promotion string failure"
      },
      accumulateFriendTokens: () => {
        if (tokenAttempt++ === 0) throw new Error("token promotion unavailable")
        return Promise.reject("token promotion string failure")
      },
      recordProcessed: () => {
        if (processedAttempt++ === 0) throw new Error("processed promotion unavailable")
        throw "processed promotion string failure"
      },
    }
    const firstResult = await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload, deps)
    const secondResult = await bluebubbles.handleBlueBubblesEvent(secondPayload, deps)

    expect(firstResult).toEqual(expect.objectContaining({ handled: true, notifiedAgent: true }))
    expect(secondResult).toEqual(expect.objectContaining({ handled: true, notifiedAgent: true }))
    expect(mocks.sendText).toHaveBeenCalledTimes(2)
    expect(mocks.postTurnPersist).toHaveBeenCalledTimes(2)
    for (const event of [
      "senses.bluebubbles_failover_state_promotion_failed",
      "senses.bluebubbles_token_promotion_failed",
      "senses.bluebubbles_processed_promotion_failed",
    ]) {
      expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({ event }))
    }
  })

  it("does not hold the accepted-send lane on a hanging ancillary token promotion", async () => {
    const hangingTokens = createDeferred<void>()
    const bluebubbles = await import("../../../senses/bluebubbles")

    await expect(bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload, {
      accumulateFriendTokens: () => hangingTokens.promise,
    })).resolves.toEqual(expect.objectContaining({
      handled: true,
      notifiedAgent: true,
    }))

    expect(mocks.postTurnPersist).toHaveBeenCalledTimes(1)
    expect(mocks.writeSemanticHandled).toHaveBeenCalledWith(
      "testagent",
      expect.objectContaining({ outcome: "message_completed" }),
    )
  })

  it("records non-Error final transport failure as observed without promoting staged state", async () => {
    mocks.sendText.mockRejectedValueOnce("transport string failure")

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)

    expect(result).toEqual(expect.objectContaining({
      handled: true,
      notifiedAgent: false,
      reason: "delivery_failed",
    }))
    expect(mocks.postTurnPersist).not.toHaveBeenCalled()
    expect(mocks.accumulateFriendTokens).not.toHaveBeenCalled()
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_final_transport_failed",
      meta: expect.objectContaining({ reason: "transport string failure" }),
    }))
  })

  it("ends the turn on a reply the letters chat refused, without a retry, and tells the agent why", async () => {
    const agentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(agentRoot)
    const { BlueBubblesSendError } = await import("../../../senses/bluebubbles/client")
    mocks.sendText.mockRejectedValueOnce(new BlueBubblesSendError({ message: "This message names a letter code.", httpStatus: null, errorCode: "letter_guard", transportInvoked: false }))

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)

    expect(result).toEqual(expect.objectContaining({ handled: true, notifiedAgent: false, reason: "letter_guard" }))
    const { getPrivateRuntimePendingDir } = await import("../../../mind/pending")
    const dir = getPrivateRuntimePendingDir("testagent", agentRoot)
    const notes = fs.readdirSync(dir).map((file) => JSON.parse(fs.readFileSync(path.join(dir, file), "utf8")))
    expect(notes).toEqual([expect.objectContaining({ content: "my iMessage reply wasn't sent, so they haven't heard back from me: This message names a letter code." })])
  })

  it("reports a durable-state write failure without hiding the final transport failure", async () => {
    const agentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(agentRoot)
    const capture = await makeStoredSemanticCapture(dmTopLevelPayload)
    const outbound = await import("../../../senses/bluebubbles/outbound-state")
    const idempotencyKey = `bluebubbles-inbound-reply:${capture.keyHash}`
    mocks.sendText.mockImplementationOnce(async () => {
      const record = outbound.readBlueBubblesOutboundRecordByIdempotencyKey(
        agentRoot,
        idempotencyKey,
      )
      if (!record) throw new Error("expected durable outbound reservation")
      fs.unlinkSync(outbound.blueBubblesOutboundRecordPath(agentRoot, record.recordId))
      throw new Error("transport failed after durable record disappeared")
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)

    expect(result).toEqual(expect.objectContaining({
      notifiedAgent: false,
      reason: "delivery_failed",
    }))
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      level: "error",
      event: "senses.bluebubbles_outbound_state_error",
      meta: expect.objectContaining({
        reason: expect.stringContaining("outbound record not found"),
      }),
    }))
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_final_transport_failed",
      meta: expect.objectContaining({
        reason: "transport failed after durable record disappeared",
      }),
    }))
  })

  it("fails closed when restart recovery finds an outbound reservation at the send boundary", async () => {
    const agentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(agentRoot)
    const capture = await makeStoredSemanticCapture(dmTopLevelPayload)
    const { reserveBlueBubblesOutbound } = await import("../../../senses/bluebubbles/outbound-state")
    reserveBlueBubblesOutbound({
      agentRoot,
      idempotencyKey: `bluebubbles-inbound-reply:${capture.keyHash}`,
      chat: {
        chatGuid: "any;-;owner@example.test",
        chatIdentifier: "owner@example.test",
        isGroup: false,
        sessionKey: "chat:any;-;owner@example.test",
        sendTarget: { kind: "chat_guid", value: "any;-;owner@example.test" },
        participantHandles: [],
      },
      attachment: {
        serverUrl: "http://bluebubbles.local",
        accountId: "default",
      },
      text: "got it",
      tempGuid: "temp-crash-window",
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)

    expect(result).toEqual(expect.objectContaining({
      handled: true,
      notifiedAgent: false,
      reason: "already_processed",
    }))
    expect(mocks.runAgent).not.toHaveBeenCalled()
    expect(mocks.sendText).not.toHaveBeenCalled()
    expect(mocks.writeSemanticHandled).toHaveBeenCalledWith(
      "testagent",
      expect.objectContaining({ outcome: "message_observed" }),
    )
  })

  it("does not resend after transport acceptance outlives its terminal semantic receipt", async () => {
    const agentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(agentRoot)
    mocks.writeSemanticHandled.mockImplementationOnce(() => {
      throw new Error("crash after accepted transport")
    })
    const bluebubbles = await import("../../../senses/bluebubbles")

    await expect(bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)).rejects.toThrow(
      "crash after accepted transport",
    )
    expect(mocks.sendText).toHaveBeenCalledTimes(1)

    // Model a fresh process: the crashed owner's in-memory claim and module
    // registries are gone, while the durable outbound record remains.
    mocks.semanticClaims.clear()
    mocks.writeSemanticHandled.mockImplementation((_agentName: string, record: any) => {
      mocks.semanticHandled.set(record.keyHash, record)
      return "semantic_handled_published"
    })
    vi.resetModules()
    const restarted = await import("../../../senses/bluebubbles")
    const result = await restarted.handleBlueBubblesEvent(dmTopLevelPayload)

    expect(result).toEqual(expect.objectContaining({
      handled: true,
      notifiedAgent: false,
      reason: "already_processed",
    }))
    expect(mocks.sendText).toHaveBeenCalledTimes(1)
    expect(mocks.writeSemanticHandled).toHaveBeenLastCalledWith(
      "testagent",
      expect.objectContaining({ outcome: "message_completed" }),
    )
  })

  it("collapses buffered model text behind failover guidance into one terminal transport", async () => {
    mocks.handleInboundTurn.mockImplementationOnce(async (input: any) => {
      const session = await input.sessionLoader.loadOrCreate()
      session.messages.push(...input.messages, { role: "assistant", content: "revoked partial answer" })
      input.callbacks.onModelStart()
      input.callbacks.onTextChunk("revoked partial answer")
      input.postTurn(
        session.messages,
        session.sessionPath,
        { input_tokens: 3, output_tokens: 2, reasoning_tokens: 0, total_tokens: 5 },
      )
      return {
        resolvedContext: defaultFriendContext,
        gateResult: { allowed: true },
        failoverMessage: "canonical failover guidance",
        sessionPath: session.sessionPath,
        messages: session.messages,
      }
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)

    expect(result).toEqual(expect.objectContaining({ notifiedAgent: true }))
    expect(mocks.sendText.mock.calls.map((call: any[]) => call[0]?.text)).toEqual([
      "canonical failover guidance",
    ])
  })

  it("keeps the message pending and discards late staged state when timeout wins before final transport", async () => {
    vi.useFakeTimers()
    const releaseProvider = createDeferred<void>()
    const promoteFailoverState = vi.fn()
    const leaseReleased = vi.fn()
    const withSessionTurnLease = vi.fn(async (sessionPath: string, work: (lease: any) => Promise<any>) => {
      try {
        return await work({ sessionPath, ownerId: "timeout-owner", ownerToken: "timeout-token" })
      } finally {
        leaseReleased()
      }
    })
    mocks.handleInboundTurn.mockImplementationOnce(async (input: any) => {
      const session = await input.sessionLoader.loadOrCreate()
      session.messages.push(...input.messages)
      input.callbacks.onModelStart()
      await releaseProvider.promise
      input.failoverState.pending = { userMessage: "late failover mutation" }
      session.messages.push({ role: "assistant", content: "late unseen assistant tail" })
      input.callbacks.onTextChunk("late unseen reply")
      input.postTurn(
        session.messages,
        session.sessionPath,
        { input_tokens: 5, output_tokens: 5, reasoning_tokens: 0, total_tokens: 10 },
      )
      await input.accumulateFriendTokens(
        input.friendStore,
        defaultFriendContext.friend.id,
        { input_tokens: 5, output_tokens: 5, reasoning_tokens: 0, total_tokens: 10 },
      )
      return {
        resolvedContext: defaultFriendContext,
        gateResult: { allowed: true },
        sessionPath: session.sessionPath,
        messages: session.messages,
      }
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    let handlingSettled = false
    const handling = bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload, { promoteFailoverState, withSessionTurnLease })
      .finally(() => { handlingSettled = true })
    for (let attempt = 0; attempt < 20 && mocks.handleInboundTurn.mock.calls.length === 0; attempt++) {
      await vi.advanceTimersByTimeAsync(0)
      await flushAsyncWork()
    }
    expect(mocks.handleInboundTurn).toHaveBeenCalledTimes(1)

    await vi.advanceTimersByTimeAsync(600_000)
    await flushAsyncWork()
    expect(handlingSettled).toBe(false)
    expect(leaseReleased).not.toHaveBeenCalled()

    releaseProvider.resolve()
    await vi.advanceTimersByTimeAsync(0)
    await expect(handling).resolves.toEqual(expect.objectContaining({
      handled: true,
      notifiedAgent: false,
      reason: "turn_timeout",
    }))
    expect(leaseReleased).toHaveBeenCalledTimes(1)
    expect(mocks.writeSemanticHandled).not.toHaveBeenCalled()
    expect(mocks.listPendingSemanticCaptures("testagent")).toHaveLength(1)
    expect(mocks.sendText).not.toHaveBeenCalledWith(expect.objectContaining({ text: "late unseen reply" }))
    expect(mocks.postTurnPersist).not.toHaveBeenCalled()
    expect(mocks.accumulateFriendTokens).not.toHaveBeenCalled()
    expect(promoteFailoverState).not.toHaveBeenCalled()
    const sendsAtTimeout = mocks.sendText.mock.calls.length

    await flushAsyncWork()

    expect(mocks.sendText).toHaveBeenCalledTimes(sendsAtTimeout)
    expect(mocks.postTurnPersist).not.toHaveBeenCalled()
    expect(mocks.accumulateFriendTokens).not.toHaveBeenCalled()
    expect(promoteFailoverState).not.toHaveBeenCalled()
  })

  it("flushes callbacks after successful pipeline run and calls finish in finally block", async () => {
    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)

    // Verify flush sent the reply text
    expect(mocks.sendText).toHaveBeenCalledWith(
      expect.objectContaining({ text: "got it" }),
    )
    // Verify typing was stopped (finish called)
    expect(mocks.setTyping).toHaveBeenCalledWith(
      expect.anything(),
      false,
      expect.any(AbortSignal),
    )
  })

  it("drops buffered callback text once outbound delivery is closed", async () => {
    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(identifierBindingPayload)
    mocks.sendText.mockClear()
    mocks.emitNervesEvent.mockClear()
    mocks.runAgent.mockImplementationOnce(async (_messages: any, callbacks: any) => {
      callbacks.onModelStart()
      callbacks.onTextChunk("this should be discarded")
      callbacks.cancelOutbound("turn_timeout")
      callbacks.onModelStart()
      callbacks.onToolStart("query_session", {})
      await callbacks.flushNow()
      callbacks.onTextChunk("this should also be discarded")
      await callbacks.flush()
      return {
        usage: { input_tokens: 1, output_tokens: 1, reasoning_tokens: 0, total_tokens: 2 },
      }
    })

    await bluebubbles.handleBlueBubblesEvent(identifierOnlyPayload)

    expect(mocks.sendText).not.toHaveBeenCalled()
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_outbound_closed",
      meta: expect.objectContaining({ chatGuid: "any;-;identifier-bound-chat", reason: "turn_timeout" }),
    }))
  })

  it("calls finish but not flush when gate rejects", async () => {
    mocks.handleInboundTurn.mockResolvedValueOnce({
      resolvedContext: defaultFriendContext,
      gateResult: {
        allowed: false,
        reason: "stranger_silent_drop",
      },
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)

    // No sendText for agent reply (gate rejected, no agent turn)
    expect(mocks.sendText).not.toHaveBeenCalled()
    // runAgent not called
    expect(mocks.runAgent).not.toHaveBeenCalled()
  })
})

describe("drainAndSendPendingBlueBubbles", () => {
  let pendingRoot: string

  function makeFriend(overrides: Partial<{
    id: string
    name: string
    trustLevel: string
    externalIds: Array<{ provider: string; externalId: string; linkedAt: string }>
  }> = {}): any {
    return {
      id: overrides.id ?? "friend-uuid-1",
      name: overrides.name ?? "Alice",
      trustLevel: overrides.trustLevel ?? "friend",
      externalIds: overrides.externalIds ?? [
        { provider: "imessage-handle", externalId: "alice@icloud.com", linkedAt: "2026-01-01" },
      ],
      tenantMemberships: [],
      toolPreferences: {},
      notes: {},
      totalTokens: 0,
      createdAt: "2026-01-01",
      updatedAt: "2026-01-01",
      schemaVersion: 1,
    }
  }

  function writePendingFile(friendId: string, key: string, content: Record<string, unknown>): string {
    const dir = path.join(pendingRoot, friendId, "bluebubbles", key)
    fs.mkdirSync(dir, { recursive: true })
    const fileName = `${Date.now()}-${Math.random().toString(36).slice(2, 8)}.json`
    const filePath = path.join(dir, fileName)
    fs.writeFileSync(filePath, JSON.stringify(content))
    return filePath
  }

  beforeEach(() => {
    vi.resetModules()
    pendingRoot = fs.mkdtempSync(path.join(os.tmpdir(), "bb-pending-test-"))
    tempDirs.push(pendingRoot)
    mocks.sendText.mockReset().mockResolvedValue({ messageGuid: "proactive-sent-guid" })
    mocks.emitNervesEvent.mockReset()
  })

  it("sends a pending message to a friend via iMessage handle", async () => {
    const friend = makeFriend()
    const friendStore = {
      get: vi.fn().mockResolvedValue(friend),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
      hasAnyFriends: vi.fn(),
      listAll: vi.fn(),
    }

    writePendingFile("friend-uuid-1", "session", {
      from: "testagent",
      friendId: "friend-uuid-1",
      channel: "bluebubbles",
      key: "session",
      content: "hey Alice, wanted to share something!",
      timestamp: Date.now(),
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.drainAndSendPendingBlueBubbles({
      createClient: () => ({
        sendText: mocks.sendText,
        editMessage: mocks.editMessage,
        setTyping: mocks.setTyping,
        markChatRead: mocks.markChatRead,
        repairEvent: mocks.repairEvent,
        getMessageText: mocks.getMessageText,
      }),
      createFriendStore: () => friendStore as any,
    }, pendingRoot)

    expect(result.sent).toBe(1)
    expect(mocks.sendText).toHaveBeenCalledWith(expect.objectContaining({
      chat: expect.objectContaining({
        chatIdentifier: "alice@icloud.com",
      }),
      text: "hey Alice, wanted to share something!",
    }))
  })

  describe("routine notices held for the return summary", () => {
    const routine = "The nightly run finished. Nothing needed from you."
    const clients = () => ({ sendText: mocks.sendText, editMessage: mocks.editMessage, setTyping: mocks.setTyping, markChatRead: mocks.markChatRead, checkHealth: mocks.checkHealth, repairEvent: mocks.repairEvent, getMessageText: mocks.getMessageText })
    const store = () => ({ get: vi.fn().mockResolvedValue(makeFriend()), put: vi.fn(), delete: vi.fn(), findByExternalId: vi.fn(), hasAnyFriends: vi.fn(), listAll: vi.fn() })

    async function withHold(hold: (...args: unknown[]) => void, run: () => Promise<void>): Promise<void> {
      vi.doMock("../../../mind/pending", async (original) => ({ ...await original<typeof import("../../../mind/pending")>(), holdNoticeForReturn: hold }))
      try { await run() } finally { vi.doUnmock("../../../mind/pending") }
    }

    it("keeps a pending routine notice and does not send it", async () => {
      const hold = vi.fn()
      const file = writePendingFile("friend-uuid-1", "session", { from: "testagent", friendId: "friend-uuid-1", channel: "bluebubbles", key: "session", content: routine, timestamp: Date.now() })
      await withHold(hold, async () => {
        const bluebubbles = await import("../../../senses/bluebubbles")
        const result = await bluebubbles.drainAndSendPendingBlueBubbles({ createClient: clients, createFriendStore: () => store() as any }, pendingRoot)
        expect(result.skipped).toBe(1)
      })
      expect(hold).toHaveBeenCalledWith(expect.any(String), "friend-uuid-1", routine)
      expect(mocks.sendText).not.toHaveBeenCalled()
      expect(fs.existsSync(file)).toBe(false)
    })

    it("keeps the pending file and counts a failure when the notice cannot be held", async () => {
      const file = writePendingFile("friend-uuid-1", "session", { from: "testagent", friendId: "friend-uuid-1", channel: "bluebubbles", key: "session", content: routine, timestamp: Date.now() })
      await withHold(() => { throw new Error("disk full") }, async () => {
        const bluebubbles = await import("../../../senses/bluebubbles")
        const result = await bluebubbles.drainAndSendPendingBlueBubbles({ createClient: clients, createFriendStore: () => store() as any }, pendingRoot)
        expect(result.failed).toBe(1)
      })
      expect(fs.existsSync(file)).toBe(true)
    })

    it("holds a proactive routine notice, or reports a send error when it cannot be held", async () => {
      const send = async () => (await import("../../../senses/bluebubbles")).sendProactiveBlueBubblesMessageToSession(
        { friendId: "friend-uuid-1", sessionKey: "chat:any;-;alice@icloud.com", text: routine },
        { createClient: clients, createFriendStore: () => store() as any },
      )
      const hold = vi.fn()
      await withHold((...args: unknown[]) => {
        hold(...args)
        if (hold.mock.calls.length > 1) throw new Error("disk full")
      }, async () => {
        expect(await send()).toEqual({ delivered: false, reason: "internal_content_blocked" })
        expect(hold).toHaveBeenCalledWith(expect.any(String), "friend-uuid-1", routine)
        expect(await send()).toEqual({ delivered: false, reason: "send_error" })
      })
      expect(mocks.sendText).not.toHaveBeenCalled()
    })
  })

  it("holds a pending untested claim and returns it to the agent's private runtime", async () => {
    const queue = vi.fn()
    vi.doMock("../../../mind/pending", async (original) => ({ ...await original<typeof import("../../../mind/pending")>(), queuePendingMessage: queue }))
    const friendStore = { get: vi.fn().mockResolvedValue(makeFriend()), put: vi.fn(), delete: vi.fn(), findByExternalId: vi.fn(), hasAnyFriends: vi.fn(), listAll: vi.fn() }
    const text = "The proof images were re-attached; whether they show in the app hasn't been tested yet."
    const file = writePendingFile("friend-uuid-1", "session", { from: "testagent", friendId: "friend-uuid-1", channel: "bluebubbles", key: "session", content: text, timestamp: Date.now() })
    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.drainAndSendPendingBlueBubbles({
      createClient: () => ({ sendText: mocks.sendText, editMessage: mocks.editMessage, setTyping: mocks.setTyping, markChatRead: mocks.markChatRead, repairEvent: mocks.repairEvent, getMessageText: mocks.getMessageText }),
      createFriendStore: () => friendStore as any,
    }, pendingRoot)
    vi.doUnmock("../../../mind/pending")
    expect(result.skipped).toBe(1)
    expect(mocks.sendText).not.toHaveBeenCalled()
    expect(fs.existsSync(file)).toBe(false)
    expect(queue).toHaveBeenCalledWith(expect.any(String), expect.objectContaining({ channel: "inner", content: expect.stringContaining(text) }))
  })

  it("drops a message the letter guard refuses, rather than retrying it on every drain, and tells the agent (2026-11-26)", async () => {
    const queue = vi.fn()
    vi.doMock("../../../mind/pending", async (original) => ({ ...await original<typeof import("../../../mind/pending")>(), queuePendingMessageOnce: queue }))
    const friendStore = { get: vi.fn().mockResolvedValue(makeFriend()), put: vi.fn(), delete: vi.fn(), findByExternalId: vi.fn(), hasAnyFriends: vi.fn(), listAll: vi.fn() }
    const file = writePendingFile("friend-uuid-1", "session", { from: "testagent", friendId: "friend-uuid-1", channel: "bluebubbles", key: "session", content: "About L7: pick 2", timestamp: Date.now() })
    const { BlueBubblesSendError } = await import("../../../senses/bluebubbles/client")
    mocks.sendText.mockRejectedValueOnce(new BlueBubblesSendError({ message: "This message names a letter code.", httpStatus: null, errorCode: "letter_guard", transportInvoked: false }))
    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.drainAndSendPendingBlueBubbles({
      createClient: () => ({ sendText: mocks.sendText, editMessage: mocks.editMessage, setTyping: mocks.setTyping, markChatRead: mocks.markChatRead, repairEvent: mocks.repairEvent, getMessageText: mocks.getMessageText }),
      createFriendStore: () => friendStore as any,
    }, pendingRoot)
    vi.doUnmock("../../../mind/pending")
    expect(result).toMatchObject({ sent: 0, skipped: 1, failed: 0 })
    expect(fs.existsSync(file)).toBe(false)
    expect(queue).toHaveBeenCalledWith(expect.any(String), expect.objectContaining({ channel: "inner", content: expect.stringContaining("This message names a letter code.") }))
  })

  it("deletes the pending file after successful send", async () => {
    const friend = makeFriend()
    const friendStore = {
      get: vi.fn().mockResolvedValue(friend),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
      hasAnyFriends: vi.fn(),
      listAll: vi.fn(),
    }

    const filePath = writePendingFile("friend-uuid-1", "session", {
      from: "testagent",
      friendId: "friend-uuid-1",
      channel: "bluebubbles",
      content: "hello!",
      timestamp: Date.now(),
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.drainAndSendPendingBlueBubbles({
      createClient: () => ({
        sendText: mocks.sendText,
        editMessage: mocks.editMessage,
        setTyping: mocks.setTyping,
        markChatRead: mocks.markChatRead,
        repairEvent: mocks.repairEvent,
        getMessageText: mocks.getMessageText,
      }),
      createFriendStore: () => friendStore as any,
    }, pendingRoot)

    expect(fs.existsSync(filePath)).toBe(false)
  })

  it("skips friends with trust level 'acquaintance'", async () => {
    const friend = makeFriend({ trustLevel: "acquaintance" })
    const friendStore = {
      get: vi.fn().mockResolvedValue(friend),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
      hasAnyFriends: vi.fn(),
      listAll: vi.fn(),
    }

    const filePath = writePendingFile("friend-uuid-1", "session", {
      from: "testagent",
      friendId: "friend-uuid-1",
      channel: "bluebubbles",
      content: "should not be sent",
      timestamp: Date.now(),
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.drainAndSendPendingBlueBubbles({
      createClient: () => ({
        sendText: mocks.sendText,
        editMessage: mocks.editMessage,
        setTyping: mocks.setTyping,
        markChatRead: mocks.markChatRead,
        repairEvent: mocks.repairEvent,
        getMessageText: mocks.getMessageText,
      }),
      createFriendStore: () => friendStore as any,
    }, pendingRoot)

    expect(result.skipped).toBe(1)
    expect(result.sent).toBe(0)
    expect(mocks.sendText).not.toHaveBeenCalled()
    // Pending file should be deleted even when skipped (don't re-process)
    expect(fs.existsSync(filePath)).toBe(false)
  })

  it("skips friends with trust level 'stranger'", async () => {
    const friend = makeFriend({ trustLevel: "stranger" })
    const friendStore = {
      get: vi.fn().mockResolvedValue(friend),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
      hasAnyFriends: vi.fn(),
      listAll: vi.fn(),
    }

    writePendingFile("friend-uuid-1", "session", {
      from: "testagent",
      friendId: "friend-uuid-1",
      channel: "bluebubbles",
      content: "should not be sent",
      timestamp: Date.now(),
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.drainAndSendPendingBlueBubbles({
      createClient: () => ({
        sendText: mocks.sendText,
        editMessage: mocks.editMessage,
        setTyping: mocks.setTyping,
        markChatRead: mocks.markChatRead,
        repairEvent: mocks.repairEvent,
        getMessageText: mocks.getMessageText,
      }),
      createFriendStore: () => friendStore as any,
    }, pendingRoot)

    expect(result.skipped).toBe(1)
    expect(mocks.sendText).not.toHaveBeenCalled()
  })

  it("allows sending to friends with trust level 'family'", async () => {
    const friend = makeFriend({ trustLevel: "family" })
    const friendStore = {
      get: vi.fn().mockResolvedValue(friend),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
      hasAnyFriends: vi.fn(),
      listAll: vi.fn(),
    }

    writePendingFile("friend-uuid-1", "session", {
      from: "testagent",
      friendId: "friend-uuid-1",
      channel: "bluebubbles",
      content: "hello family!",
      timestamp: Date.now(),
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.drainAndSendPendingBlueBubbles({
      createClient: () => ({
        sendText: mocks.sendText,
        editMessage: mocks.editMessage,
        setTyping: mocks.setTyping,
        markChatRead: mocks.markChatRead,
        repairEvent: mocks.repairEvent,
        getMessageText: mocks.getMessageText,
      }),
      createFriendStore: () => friendStore as any,
    }, pendingRoot)

    expect(result.sent).toBe(1)
    expect(mocks.sendText).toHaveBeenCalled()
  })

  it("skips group chat external IDs (starting with 'group:')", async () => {
    const friend = makeFriend({
      externalIds: [
        { provider: "imessage-handle", externalId: "group:chat123", linkedAt: "2026-01-01" },
      ],
    })
    const friendStore = {
      get: vi.fn().mockResolvedValue(friend),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
      hasAnyFriends: vi.fn(),
      listAll: vi.fn(),
    }

    writePendingFile("friend-uuid-1", "session", {
      from: "testagent",
      friendId: "friend-uuid-1",
      channel: "bluebubbles",
      content: "should not go to group",
      timestamp: Date.now(),
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.drainAndSendPendingBlueBubbles({
      createClient: () => ({
        sendText: mocks.sendText,
        editMessage: mocks.editMessage,
        setTyping: mocks.setTyping,
        markChatRead: mocks.markChatRead,
        repairEvent: mocks.repairEvent,
        getMessageText: mocks.getMessageText,
      }),
      createFriendStore: () => friendStore as any,
    }, pendingRoot)

    expect(result.skipped).toBe(1)
    expect(mocks.sendText).not.toHaveBeenCalled()
  })

  it("skips friend with no iMessage handle and logs warning", async () => {
    const friend = makeFriend({
      externalIds: [
        { provider: "aad", externalId: "aad-object-id", linkedAt: "2026-01-01" },
      ],
    })
    const friendStore = {
      get: vi.fn().mockResolvedValue(friend),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
      hasAnyFriends: vi.fn(),
      listAll: vi.fn(),
    }

    writePendingFile("friend-uuid-1", "session", {
      from: "testagent",
      friendId: "friend-uuid-1",
      channel: "bluebubbles",
      content: "no imessage handle",
      timestamp: Date.now(),
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.drainAndSendPendingBlueBubbles({
      createClient: () => ({
        sendText: mocks.sendText,
        editMessage: mocks.editMessage,
        setTyping: mocks.setTyping,
        markChatRead: mocks.markChatRead,
        repairEvent: mocks.repairEvent,
        getMessageText: mocks.getMessageText,
      }),
      createFriendStore: () => friendStore as any,
    }, pendingRoot)

    expect(result.skipped).toBe(1)
    expect(mocks.sendText).not.toHaveBeenCalled()
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(
      expect.objectContaining({
        level: "warn",
        event: "senses.bluebubbles_proactive_no_handle",
      }),
    )
  })

  it("skips friend that cannot be found in the store", async () => {
    const friendStore = {
      get: vi.fn().mockResolvedValue(null),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
      hasAnyFriends: vi.fn(),
      listAll: vi.fn(),
    }

    writePendingFile("friend-uuid-missing", "session", {
      from: "testagent",
      friendId: "friend-uuid-missing",
      channel: "bluebubbles",
      content: "unknown friend",
      timestamp: Date.now(),
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.drainAndSendPendingBlueBubbles({
      createClient: () => ({
        sendText: mocks.sendText,
        editMessage: mocks.editMessage,
        setTyping: mocks.setTyping,
        markChatRead: mocks.markChatRead,
        repairEvent: mocks.repairEvent,
        getMessageText: mocks.getMessageText,
      }),
      createFriendStore: () => friendStore as any,
    }, pendingRoot)

    expect(result.skipped).toBe(1)
    expect(mocks.sendText).not.toHaveBeenCalled()
  })

  it("handles sendText failure gracefully", async () => {
    const friend = makeFriend()
    const friendStore = {
      get: vi.fn().mockResolvedValue(friend),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
      hasAnyFriends: vi.fn(),
      listAll: vi.fn(),
    }

    mocks.sendText.mockRejectedValueOnce(new Error("network failure"))

    writePendingFile("friend-uuid-1", "session", {
      from: "testagent",
      friendId: "friend-uuid-1",
      channel: "bluebubbles",
      content: "this will fail to send",
      timestamp: Date.now(),
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.drainAndSendPendingBlueBubbles({
      createClient: () => ({
        sendText: mocks.sendText,
        editMessage: mocks.editMessage,
        setTyping: mocks.setTyping,
        markChatRead: mocks.markChatRead,
        repairEvent: mocks.repairEvent,
        getMessageText: mocks.getMessageText,
      }),
      createFriendStore: () => friendStore as any,
    }, pendingRoot)

    expect(result.failed).toBe(1)
    expect(result.sent).toBe(0)
  })

  it("returns zero counts when no pending directories exist", async () => {
    const friendStore = {
      get: vi.fn(),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
      hasAnyFriends: vi.fn(),
      listAll: vi.fn(),
    }

    const emptyRoot = fs.mkdtempSync(path.join(os.tmpdir(), "bb-pending-empty-"))
    tempDirs.push(emptyRoot)

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.drainAndSendPendingBlueBubbles({
      createClient: () => ({
        sendText: mocks.sendText,
        editMessage: mocks.editMessage,
        setTyping: mocks.setTyping,
        markChatRead: mocks.markChatRead,
        repairEvent: mocks.repairEvent,
        getMessageText: mocks.getMessageText,
      }),
      createFriendStore: () => friendStore as any,
    }, emptyRoot)

    expect(result.sent).toBe(0)
    expect(result.skipped).toBe(0)
    expect(result.failed).toBe(0)
  })

  it("processes multiple pending messages across different friends", async () => {
    const alice = makeFriend({ id: "alice-uuid", name: "Alice" })
    const bob = makeFriend({
      id: "bob-uuid",
      name: "Bob",
      externalIds: [
        { provider: "imessage-handle", externalId: "bob@icloud.com", linkedAt: "2026-01-01" },
      ],
    })
    const friendStore = {
      get: vi.fn().mockImplementation(async (id: string) => {
        if (id === "alice-uuid") return alice
        if (id === "bob-uuid") return bob
        return null
      }),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
      hasAnyFriends: vi.fn(),
      listAll: vi.fn(),
    }

    writePendingFile("alice-uuid", "session", {
      from: "testagent",
      friendId: "alice-uuid",
      channel: "bluebubbles",
      content: "hey Alice!",
      timestamp: Date.now(),
    })

    writePendingFile("bob-uuid", "session", {
      from: "testagent",
      friendId: "bob-uuid",
      channel: "bluebubbles",
      content: "hey Bob!",
      timestamp: Date.now(),
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.drainAndSendPendingBlueBubbles({
      createClient: () => ({
        sendText: mocks.sendText,
        editMessage: mocks.editMessage,
        setTyping: mocks.setTyping,
        markChatRead: mocks.markChatRead,
        repairEvent: mocks.repairEvent,
        getMessageText: mocks.getMessageText,
      }),
      createFriendStore: () => friendStore as any,
    }, pendingRoot)

    expect(result.sent).toBe(2)
    expect(mocks.sendText).toHaveBeenCalledTimes(2)
  })

  it("handles non-existent pending root gracefully", async () => {
    const friendStore = {
      get: vi.fn(),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
      hasAnyFriends: vi.fn(),
      listAll: vi.fn(),
    }

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.drainAndSendPendingBlueBubbles({
      createClient: () => ({
        sendText: mocks.sendText,
        editMessage: mocks.editMessage,
        setTyping: mocks.setTyping,
        markChatRead: mocks.markChatRead,
        repairEvent: mocks.repairEvent,
        getMessageText: mocks.getMessageText,
      }),
      createFriendStore: () => friendStore as any,
    }, "/nonexistent/pending/root")

    expect(result.sent).toBe(0)
    expect(result.skipped).toBe(0)
    expect(result.failed).toBe(0)
  })

  it("ignores non-bluebubbles channel directories", async () => {
    // Write a pending file under "teams" channel -- should be ignored by BB drain
    const teamsDir = path.join(pendingRoot, "friend-uuid-1", "teams", "session")
    fs.mkdirSync(teamsDir, { recursive: true })
    fs.writeFileSync(
      path.join(teamsDir, `${Date.now()}-abc.json`),
      JSON.stringify({ from: "testagent", content: "teams msg", timestamp: Date.now() }),
    )

    const friendStore = {
      get: vi.fn(),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
      hasAnyFriends: vi.fn(),
      listAll: vi.fn(),
    }

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.drainAndSendPendingBlueBubbles({
      createClient: () => ({
        sendText: mocks.sendText,
        editMessage: mocks.editMessage,
        setTyping: mocks.setTyping,
        markChatRead: mocks.markChatRead,
        repairEvent: mocks.repairEvent,
        getMessageText: mocks.getMessageText,
      }),
      createFriendStore: () => friendStore as any,
    }, pendingRoot)

    expect(result.sent).toBe(0)
    expect(mocks.sendText).not.toHaveBeenCalled()
  })

  it("uses default pending root from getAgentRoot when not provided", async () => {
    const friendStore = {
      get: vi.fn(),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
      hasAnyFriends: vi.fn(),
      listAll: vi.fn(),
    }

    const bluebubbles = await import("../../../senses/bluebubbles")
    // Call without pendingRoot -- the per-test agent root has no pending directory.
    const result = await bluebubbles.drainAndSendPendingBlueBubbles({
      createClient: () => ({
        sendText: mocks.sendText,
        editMessage: mocks.editMessage,
        setTyping: mocks.setTyping,
        markChatRead: mocks.markChatRead,
        repairEvent: mocks.repairEvent,
        getMessageText: mocks.getMessageText,
      }),
      createFriendStore: () => friendStore as any,
    })

    expect(result.sent).toBe(0)
    expect(result.skipped).toBe(0)
    expect(result.failed).toBe(0)
  })

  it("skips unreadable key directories gracefully", async () => {
    const friendStore = {
      get: vi.fn(),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
      hasAnyFriends: vi.fn(),
      listAll: vi.fn(),
    }

    // Create a file where a directory is expected (key path)
    const bbDir = path.join(pendingRoot, "friend-uuid-1", "bluebubbles")
    fs.mkdirSync(bbDir, { recursive: true })
    fs.writeFileSync(path.join(bbDir, "not-a-directory"), "oops")

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.drainAndSendPendingBlueBubbles({
      createClient: () => ({
        sendText: mocks.sendText,
        editMessage: mocks.editMessage,
        setTyping: mocks.setTyping,
        markChatRead: mocks.markChatRead,
        repairEvent: mocks.repairEvent,
        getMessageText: mocks.getMessageText,
      }),
      createFriendStore: () => friendStore as any,
    }, pendingRoot)

    expect(result.sent).toBe(0)
    expect(result.failed).toBe(0)
  })

  it("handles invalid JSON in pending file gracefully", async () => {
    const friendStore = {
      get: vi.fn(),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
      hasAnyFriends: vi.fn(),
      listAll: vi.fn(),
    }

    // Write an invalid JSON file
    const dir = path.join(pendingRoot, "friend-uuid-1", "bluebubbles", "session")
    fs.mkdirSync(dir, { recursive: true })
    const filePath = path.join(dir, `${Date.now()}-bad.json`)
    fs.writeFileSync(filePath, "not valid json {{{")

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.drainAndSendPendingBlueBubbles({
      createClient: () => ({
        sendText: mocks.sendText,
        editMessage: mocks.editMessage,
        setTyping: mocks.setTyping,
        markChatRead: mocks.markChatRead,
        repairEvent: mocks.repairEvent,
        getMessageText: mocks.getMessageText,
      }),
      createFriendStore: () => friendStore as any,
    }, pendingRoot)

    expect(result.failed).toBe(1)
    expect(fs.existsSync(filePath)).toBe(false)
  })

  it("skips pending messages with non-string content field", async () => {
    const friend = makeFriend()
    const friendStore = {
      get: vi.fn().mockResolvedValue(friend),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
      hasAnyFriends: vi.fn(),
      listAll: vi.fn(),
    }

    writePendingFile("friend-uuid-1", "session", {
      from: "testagent",
      friendId: "friend-uuid-1",
      channel: "bluebubbles",
      content: 12345,
      timestamp: Date.now(),
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.drainAndSendPendingBlueBubbles({
      createClient: () => ({
        sendText: mocks.sendText,
        editMessage: mocks.editMessage,
        setTyping: mocks.setTyping,
        markChatRead: mocks.markChatRead,
        repairEvent: mocks.repairEvent,
        getMessageText: mocks.getMessageText,
      }),
      createFriendStore: () => friendStore as any,
    }, pendingRoot)

    expect(result.skipped).toBe(1)
    expect(mocks.sendText).not.toHaveBeenCalled()
  })

  it("treats undefined trustLevel as disallowed", async () => {
    const friend = makeFriend({ trustLevel: undefined as any })
    // Ensure trustLevel is genuinely undefined
    delete (friend as any).trustLevel
    const friendStore = {
      get: vi.fn().mockResolvedValue(friend),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
      hasAnyFriends: vi.fn(),
      listAll: vi.fn(),
    }

    writePendingFile("friend-uuid-1", "session", {
      from: "testagent",
      friendId: "friend-uuid-1",
      channel: "bluebubbles",
      content: "trust undefined",
      timestamp: Date.now(),
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.drainAndSendPendingBlueBubbles({
      createClient: () => ({
        sendText: mocks.sendText,
        editMessage: mocks.editMessage,
        setTyping: mocks.setTyping,
        markChatRead: mocks.markChatRead,
        repairEvent: mocks.repairEvent,
        getMessageText: mocks.getMessageText,
      }),
      createFriendStore: () => friendStore as any,
    }, pendingRoot)

    expect(result.skipped).toBe(1)
    expect(mocks.sendText).not.toHaveBeenCalled()
  })

  it("handles non-Error thrown from sendText", async () => {
    const friend = makeFriend()
    const friendStore = {
      get: vi.fn().mockResolvedValue(friend),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
      hasAnyFriends: vi.fn(),
      listAll: vi.fn(),
    }

    mocks.sendText.mockRejectedValueOnce("string error thrown")

    writePendingFile("friend-uuid-1", "session", {
      from: "testagent",
      friendId: "friend-uuid-1",
      channel: "bluebubbles",
      content: "this will fail with string throw",
      timestamp: Date.now(),
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.drainAndSendPendingBlueBubbles({
      createClient: () => ({
        sendText: mocks.sendText,
        editMessage: mocks.editMessage,
        setTyping: mocks.setTyping,
        markChatRead: mocks.markChatRead,
        repairEvent: mocks.repairEvent,
        getMessageText: mocks.getMessageText,
      }),
      createFriendStore: () => friendStore as any,
    }, pendingRoot)

    expect(result.failed).toBe(1)
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(
      expect.objectContaining({
        event: "senses.bluebubbles_proactive_send_error",
        meta: expect.objectContaining({
          reason: "string error thrown",
        }),
      }),
    )
  })

  it("skips pending messages with empty content", async () => {
    const friend = makeFriend()
    const friendStore = {
      get: vi.fn().mockResolvedValue(friend),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
      hasAnyFriends: vi.fn(),
      listAll: vi.fn(),
    }

    const filePath = writePendingFile("friend-uuid-1", "session", {
      from: "testagent",
      friendId: "friend-uuid-1",
      channel: "bluebubbles",
      content: "   ",
      timestamp: Date.now(),
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.drainAndSendPendingBlueBubbles({
      createClient: () => ({
        sendText: mocks.sendText,
        editMessage: mocks.editMessage,
        setTyping: mocks.setTyping,
        markChatRead: mocks.markChatRead,
        repairEvent: mocks.repairEvent,
        getMessageText: mocks.getMessageText,
      }),
      createFriendStore: () => friendStore as any,
    }, pendingRoot)

    expect(result.skipped).toBe(1)
    expect(mocks.sendText).not.toHaveBeenCalled()
    expect(fs.existsSync(filePath)).toBe(false)
  })

  it("handles friend store get() throwing an error", async () => {
    const friendStore = {
      get: vi.fn().mockRejectedValue(new Error("disk read error")),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
      hasAnyFriends: vi.fn(),
      listAll: vi.fn(),
    }

    writePendingFile("friend-uuid-1", "session", {
      from: "testagent",
      friendId: "friend-uuid-1",
      channel: "bluebubbles",
      content: "store will throw",
      timestamp: Date.now(),
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.drainAndSendPendingBlueBubbles({
      createClient: () => ({
        sendText: mocks.sendText,
        editMessage: mocks.editMessage,
        setTyping: mocks.setTyping,
        markChatRead: mocks.markChatRead,
        repairEvent: mocks.repairEvent,
        getMessageText: mocks.getMessageText,
      }),
      createFriendStore: () => friendStore as any,
    }, pendingRoot)

    expect(result.skipped).toBe(1)
    expect(mocks.sendText).not.toHaveBeenCalled()
  })

  it("picks the first non-group iMessage handle when friend has multiple externalIds", async () => {
    const friend = makeFriend({
      externalIds: [
        { provider: "aad", externalId: "aad-id", linkedAt: "2026-01-01" },
        { provider: "imessage-handle", externalId: "group:chat456", linkedAt: "2026-01-01" },
        { provider: "imessage-handle", externalId: "alice@icloud.com", linkedAt: "2026-01-01" },
      ],
    })
    const friendStore = {
      get: vi.fn().mockResolvedValue(friend),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
      hasAnyFriends: vi.fn(),
      listAll: vi.fn(),
    }

    writePendingFile("friend-uuid-1", "session", {
      from: "testagent",
      friendId: "friend-uuid-1",
      channel: "bluebubbles",
      content: "should use non-group handle",
      timestamp: Date.now(),
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.drainAndSendPendingBlueBubbles({
      createClient: () => ({
        sendText: mocks.sendText,
        editMessage: mocks.editMessage,
        setTyping: mocks.setTyping,
        markChatRead: mocks.markChatRead,
        repairEvent: mocks.repairEvent,
        getMessageText: mocks.getMessageText,
      }),
      createFriendStore: () => friendStore as any,
    }, pendingRoot)

    expect(result.sent).toBe(1)
    expect(mocks.sendText).toHaveBeenCalledWith(expect.objectContaining({
      chat: expect.objectContaining({
        chatIdentifier: "alice@icloud.com",
      }),
    }))
  })

  it("skips pending messages that contain internal content", async () => {
    const friend = makeFriend()
    const friendStore = {
      get: vi.fn().mockResolvedValue(friend),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
      hasAnyFriends: vi.fn(),
      listAll: vi.fn(),
    }

    const filePath = writePendingFile("friend-uuid-1", "session", {
      from: "testagent",
      friendId: "friend-uuid-1",
      channel: "bluebubbles",
      content: "heartbeat check-in: same state, nothing new",
      timestamp: Date.now(),
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.drainAndSendPendingBlueBubbles({
      createClient: () => ({
        sendText: mocks.sendText,
        editMessage: mocks.editMessage,
        setTyping: mocks.setTyping,
        markChatRead: mocks.markChatRead,
        repairEvent: mocks.repairEvent,
        getMessageText: mocks.getMessageText,
      }),
      createFriendStore: () => friendStore as any,
    }, pendingRoot)

    expect(result.skipped).toBe(1)
    expect(result.sent).toBe(0)
    expect(mocks.sendText).not.toHaveBeenCalled()
    expect(fs.existsSync(filePath)).toBe(false)
  })

  it("drops pending messages whose content carries internal meta markers and deletes the file", async () => {
    const friend = makeFriend()
    const friendStore = {
      get: vi.fn().mockResolvedValue(friend),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
      hasAnyFriends: vi.fn(),
      listAll: vi.fn(),
    }

    const filePath = writePendingFile("friend-uuid-1", "session", {
      from: "testagent",
      friendId: "friend-uuid-1",
      channel: "bluebubbles",
      content: "[surfaced from inner dialog] this should not be retried",
      timestamp: Date.now(),
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.drainAndSendPendingBlueBubbles({
      createClient: () => ({
        sendText: mocks.sendText,
        editMessage: mocks.editMessage,
        setTyping: mocks.setTyping,
        markChatRead: mocks.markChatRead,
        repairEvent: mocks.repairEvent,
        getMessageText: mocks.getMessageText,
      }),
      createFriendStore: () => friendStore as any,
    }, pendingRoot)

    expect(result.skipped).toBe(1)
    expect(result.sent).toBe(0)
    expect(mocks.sendText).not.toHaveBeenCalled()
    expect(fs.existsSync(filePath)).toBe(false)
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(
      expect.objectContaining({
        level: "warn",
        event: "senses.bluebubbles_meta_blocked",
        meta: expect.objectContaining({ site: "drain" }),
      }),
    )
  })

  it("blocks pending messages with reasoning <think> tags but still sends sibling normal pending messages", async () => {
    const friend = makeFriend()
    const friendStore = {
      get: vi.fn().mockResolvedValue(friend),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
      hasAnyFriends: vi.fn(),
      listAll: vi.fn(),
    }

    const blockedPath = writePendingFile("friend-uuid-1", "session", {
      from: "testagent",
      friendId: "friend-uuid-1",
      channel: "bluebubbles",
      content: "<think>private reasoning leaked</think>",
      timestamp: Date.now() - 1000,
    })

    // Sleep briefly so file ordering by timestamp is stable
    const allowedPath = writePendingFile("friend-uuid-1", "session", {
      from: "testagent",
      friendId: "friend-uuid-1",
      channel: "bluebubbles",
      content: "hey friend, just checking in",
      timestamp: Date.now(),
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.drainAndSendPendingBlueBubbles({
      createClient: () => ({
        sendText: mocks.sendText,
        editMessage: mocks.editMessage,
        setTyping: mocks.setTyping,
        markChatRead: mocks.markChatRead,
        repairEvent: mocks.repairEvent,
        getMessageText: mocks.getMessageText,
      }),
      createFriendStore: () => friendStore as any,
    }, pendingRoot)

    expect(result.skipped).toBe(1)
    expect(result.sent).toBe(1)
    expect(fs.existsSync(blockedPath)).toBe(false)
    expect(fs.existsSync(allowedPath)).toBe(false)
    expect(mocks.sendText).toHaveBeenCalledTimes(1)
    expect(mocks.sendText).toHaveBeenCalledWith(expect.objectContaining({
      text: "hey friend, just checking in",
    }))
  })
})

describe("sendProactiveBlueBubblesMessageToSession", () => {
  function makeFriend(overrides: Partial<{
    id: string
    name: string
    trustLevel: string
    externalIds: Array<{ provider: string; externalId: string; linkedAt: string }>
  }> = {}): any {
    return {
      id: overrides.id ?? "friend-uuid-1",
      name: overrides.name ?? "Alice",
      trustLevel: overrides.trustLevel ?? "friend",
      externalIds: overrides.externalIds ?? [
        { provider: "imessage-handle", externalId: "alice@icloud.com", linkedAt: "2026-01-01" },
      ],
      tenantMemberships: [],
      toolPreferences: {},
      notes: {},
      totalTokens: 0,
      createdAt: "2026-01-01",
      updatedAt: "2026-01-01",
      schemaVersion: 1,
    }
  }

  beforeEach(() => {
    mocks.sendText.mockReset().mockResolvedValue({ messageGuid: "proactive-sent-guid" })
    mocks.emitNervesEvent.mockReset()
  })

  describe("with an image", () => {
    const friendStore = () => ({ get: vi.fn().mockResolvedValue(makeFriend()), put: vi.fn(), delete: vi.fn(), findByExternalId: vi.fn(), hasAnyFriends: vi.fn(), listAll: vi.fn() })
    const clientWith = (sendAttachment?: any) => ({
      sendText: mocks.sendText, ...(sendAttachment ? { sendAttachment } : {}), editMessage: mocks.editMessage, setTyping: mocks.setTyping,
      markChatRead: mocks.markChatRead, checkHealth: mocks.checkHealth, repairEvent: mocks.repairEvent, getMessageText: mocks.getMessageText,
    })
    const send = async (imagePath: string, sendAttachment?: any) => {
      const bluebubbles = await import("../../../senses/bluebubbles")
      return bluebubbles.sendProactiveBlueBubblesMessageToSession(
        { friendId: "friend-uuid-1", sessionKey: "chat:any;-;alice@icloud.com", text: "here you go", imagePath },
        { createClient: () => clientWith(sendAttachment) as any, createFriendStore: () => friendStore() as any },
      )
    }
    const tmpFile = async (name: string, bytes: Buffer) => {
      const fsMod = await import("fs"); const osMod = await import("os"); const pathMod = await import("path")
      const dir = fsMod.mkdtempSync(pathMod.join(osMod.tmpdir(), "proactive-image-"))
      const file = pathMod.join(dir, name)
      fsMod.writeFileSync(file, bytes)
      return file
    }

    it("sends the image, then the text", async () => {
      const sendAttachment = vi.fn().mockResolvedValue(undefined)
      const file = await tmpFile("shot.jpg", Buffer.from([0xff, 0xd8, 0xff]))
      expect(await send(file, sendAttachment)).toEqual({ delivered: true })
      expect(sendAttachment).toHaveBeenCalledWith(expect.objectContaining({ file: expect.objectContaining({ name: "shot.jpg", contentType: "image/jpeg" }) }))
      expect(sendAttachment.mock.invocationCallOrder[0]).toBeLessThan(mocks.sendText.mock.invocationCallOrder[0])
    })

    it("sends nothing when the file is missing, not an image, or the connection takes no files", async () => {
      const sendAttachment = vi.fn()
      expect(await send("/nonexistent/shot.jpg", sendAttachment)).toMatchObject({ delivered: false, reason: "image_unsendable" })
      const doc = await tmpFile("notes.txt", Buffer.from("hi"))
      expect(await send(doc, sendAttachment)).toEqual({ delivered: false, reason: "image_unsendable", detail: "notes.txt is not an image" })
      const png = await tmpFile("a.png", Buffer.from([1]))
      expect(await send(png)).toMatchObject({ reason: "image_unsendable", detail: "this iMessage connection can't send files" })
      expect(sendAttachment).not.toHaveBeenCalled()
      expect(mocks.sendText).not.toHaveBeenCalled()
    })

    it("refuses text naming a letter code in the letters chat before the image goes", async () => {
      const agentRoot = mocks.getAgentRoot()
      const { writeAnsweringHandle } = await import("../../../heart/letters/answering")
      writeAnsweringHandle(path.join(agentRoot, "state", "letters"), "friend-uuid-1", "alice@icloud.com")
      const sendAttachment = vi.fn()
      const png = await tmpFile("a.png", Buffer.from([1]))
      const bluebubbles = await import("../../../senses/bluebubbles")
      const sent = await bluebubbles.sendProactiveBlueBubblesMessageToSession(
        { friendId: "friend-uuid-1", sessionKey: "chat:any;-;alice@icloud.com", text: "about L7", imagePath: png },
        { createClient: () => clientWith(sendAttachment) as any, createFriendStore: () => friendStore() as any },
      )
      expect(sent).toEqual({ delivered: false, reason: "letter_guard", detail: expect.stringMatching(/^This message names a letter code/) })
      expect(sendAttachment).not.toHaveBeenCalled()
      expect(mocks.sendText).not.toHaveBeenCalled()
    })

    it("reports a failed image send as not delivered, without sending the text", async () => {
      const sendAttachment = vi.fn().mockRejectedValue(new Error("boom"))
      const png = await tmpFile("a.png", Buffer.from([1]))
      expect(await send(png, sendAttachment)).toEqual({ delivered: false, reason: "send_error" })
      expect(mocks.sendText).not.toHaveBeenCalled()
    })

    it("reports delivery unknown when the image went but the text failed", async () => {
      mocks.sendText.mockRejectedValueOnce(new Error("text boom"))
      const png = await tmpFile("a.png", Buffer.from([1]))
      expect(await send(png, vi.fn().mockResolvedValue(undefined))).toEqual({ delivered: false, reason: "send_error", delivery: { state: "unknown" } })
    })
  })

  it("sends proactively to a specific BlueBubbles session key", async () => {
    const friendStore = {
      get: vi.fn().mockResolvedValue(makeFriend()),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
      hasAnyFriends: vi.fn(),
      listAll: vi.fn(),
    }

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.sendProactiveBlueBubblesMessageToSession({
      friendId: "friend-uuid-1",
      sessionKey: "chat:any;-;alice@icloud.com",
      text: "surface this now",
    }, {
      createClient: () => ({
        sendText: mocks.sendText,
        editMessage: mocks.editMessage,
        setTyping: mocks.setTyping,
        markChatRead: mocks.markChatRead,
        checkHealth: mocks.checkHealth,
        repairEvent: mocks.repairEvent,
        getMessageText: mocks.getMessageText,
      }),
      createFriendStore: () => friendStore as any,
    })

    expect(result).toEqual({ delivered: true })
    expect(mocks.sendText).toHaveBeenCalledWith(expect.objectContaining({
      chat: expect.objectContaining({
        chatGuid: "any;-;alice@icloud.com",
        chatIdentifier: "alice@icloud.com",
        sessionKey: "chat:any;-;alice@icloud.com",
      }),
      text: "surface this now",
    }))
  })

  function proactiveDeps(friend: any) {
    const friendStore = { get: vi.fn().mockResolvedValue(friend), put: vi.fn(), delete: vi.fn(), findByExternalId: vi.fn(), hasAnyFriends: vi.fn(), listAll: vi.fn() }
    return {
      createClient: () => ({
        sendText: mocks.sendText, editMessage: mocks.editMessage, setTyping: mocks.setTyping, markChatRead: mocks.markChatRead,
        checkHealth: mocks.checkHealth, repairEvent: mocks.repairEvent, getMessageText: mocks.getMessageText,
      }),
      createFriendStore: () => friendStore as any,
    } as any
  }

  it("records the delivered text into the chat session with origin shepherd", async () => {
    outbound.record.mockClear()
    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.sendProactiveBlueBubblesMessageToSession({
      friendId: "friend-uuid-1", sessionKey: "chat:any;-;alice@icloud.com", text: "Your agent needs you.", deliveryId: "shepherd:d1", origin: "shepherd",
    }, proactiveDeps(makeFriend({ trustLevel: "family" })))
    expect(result).toEqual({ delivered: true })
    expect(outbound.record).toHaveBeenCalledWith({
      agentRoot: mocks.getAgentRoot(), friendId: "friend-uuid-1", channel: "bluebubbles", key: "chat:any;-;alice@icloud.com",
      content: "Your agent needs you.", origin: "shepherd", deliveryId: "shepherd:d1", originLabel: "Shepherd",
    })
  })

  it("sendText throwing BlueBubblesHostAccountError returns host_account_refused", async () => {
    outbound.record.mockClear()
    const { BlueBubblesHostAccountError } = await import("../../../senses/bluebubbles/host-account-verifier")
    mocks.sendText.mockRejectedValueOnce(new BlueBubblesHostAccountError("signed in to another Apple ID"))
    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.sendProactiveBlueBubblesMessageToSession({
      friendId: "friend-uuid-1", sessionKey: "chat:any;-;alice@icloud.com", text: "hello",
    }, proactiveDeps(makeFriend({ trustLevel: "family" })))
    expect(result).toEqual({ delivered: false, reason: "host_account_refused" })
    expect(outbound.record).not.toHaveBeenCalled()
  })

  it("records under the DM the server actually sent into", async () => {
    outbound.record.mockClear()
    mocks.sendText.mockResolvedValueOnce({ messageGuid: "m1", chatGuid: "iMessage;-;alice@icloud.com" })
    const bluebubbles = await import("../../../senses/bluebubbles")
    const friend = makeFriend({ trustLevel: "family", externalIds: [{ provider: "imessage-handle", externalId: "alice@icloud.com", linkedAt: "2026-01-01" }] })
    await bluebubbles.sendProactiveBlueBubblesMessageToSession({ friendId: "friend-uuid-1", sessionKey: "shepherd", text: "hello" }, proactiveDeps(friend))
    expect(outbound.record).toHaveBeenLastCalledWith(expect.objectContaining({ key: "chat:iMessage;-;alice@icloud.com" }))
    mocks.sendText.mockResolvedValueOnce({ messageGuid: "m2", chatGuid: "iMessage;+;group-1" })
    await bluebubbles.sendProactiveBlueBubblesMessageToSession({ friendId: "friend-uuid-1", sessionKey: "shepherd", text: "again" }, proactiveDeps(friend))
    expect(outbound.record).toHaveBeenLastCalledWith(expect.objectContaining({ key: "chat:any;-;alice@icloud.com" }))
  })

  it("a chat identifier key records under that same key", async () => {
    outbound.record.mockClear()
    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.sendProactiveBlueBubblesMessageToSession({ friendId: "friend-uuid-1", sessionKey: "chat_identifier:bob@icloud.com", text: "hello" },
      proactiveDeps(makeFriend({ trustLevel: "family", externalIds: [] })))
    expect(outbound.record).toHaveBeenLastCalledWith(expect.objectContaining({ key: "chat_identifier:bob@icloud.com" }))
  })

  it("a delivered send stays delivered when it cannot be saved into the chat", async () => {
    outbound.record.mockClear()
    mocks.getAgentRoot.mockImplementationOnce(() => { throw new Error("no agent name") })
    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.sendProactiveBlueBubblesMessageToSession({
      friendId: "friend-uuid-1", sessionKey: "shepherd", text: "hello",
    }, proactiveDeps(makeFriend({ trustLevel: "family", externalIds: [{ provider: "imessage-handle", externalId: "alice@icloud.com", linkedAt: "2026-01-01" }] })))
    expect(result).toEqual({ delivered: true })
    expect(outbound.record).not.toHaveBeenCalled()
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({ level: "warn", event: "senses.bluebubbles_proactive_record_error" }))
    mocks.getAgentRoot.mockImplementationOnce(() => { throw "no agent name" })
    expect(await bluebubbles.sendProactiveBlueBubblesMessageToSession({
      friendId: "friend-uuid-1", sessionKey: "shepherd", text: "again",
    }, proactiveDeps(makeFriend({ trustLevel: "family", externalIds: [{ provider: "imessage-handle", externalId: "alice@icloud.com", linkedAt: "2026-01-01" }] })))).toEqual({ delivered: true })
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({ event: "senses.bluebubbles_proactive_record_error", meta: expect.objectContaining({ error: "no agent name" }) }))
  })

  it("a chat it cannot find returns missing_target, so the caller may send again", async () => {
    outbound.record.mockClear()
    const { BlueBubblesSendError } = await import("../../../senses/bluebubbles/client")
    mocks.sendText.mockRejectedValueOnce(new BlueBubblesSendError({ message: "no chat", httpStatus: null, errorCode: "chat_unresolved", transportInvoked: false }))
    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.sendProactiveBlueBubblesMessageToSession({
      friendId: "friend-uuid-1", sessionKey: "shepherd", text: "hello",
    }, proactiveDeps(makeFriend({ trustLevel: "family", externalIds: [{ provider: "imessage-handle", externalId: "alice@icloud.com", linkedAt: "2026-01-01" }] })))
    expect(result).toEqual({ delivered: false, reason: "missing_target" })
    expect(outbound.record).not.toHaveBeenCalled()
  })

  it("a non-chat key records under the DM chat key", async () => {
    outbound.record.mockClear()
    const bluebubbles = await import("../../../senses/bluebubbles")
    const friend = makeFriend({ trustLevel: "family", externalIds: [{ provider: "imessage-handle", externalId: "Alice@iCloud.com", linkedAt: "2026-01-01" }] })
    await bluebubbles.sendProactiveBlueBubblesMessageToSession({ friendId: "friend-uuid-1", sessionKey: "shepherd", text: "hello" }, proactiveDeps(friend))
    expect(outbound.record).toHaveBeenLastCalledWith(expect.objectContaining({
      key: "chat:any;-;Alice@iCloud.com", origin: "proactive", originLabel: "a proactive message", deliveryId: expect.stringMatching(/^proactive:/),
    }))

    const dmDir = path.join(mocks.getAgentRoot(), "state", "sessions", "friend-uuid-1", "bluebubbles")
    fs.mkdirSync(dmDir, { recursive: true })
    fs.writeFileSync(path.join(dmDir, "chat_identifier_x.json"), "{}")
    fs.writeFileSync(path.join(dmDir, "chat_iMessage;-;alice@icloud.com.json"), "{}")
    await bluebubbles.sendProactiveBlueBubblesMessageToSession({ friendId: "friend-uuid-1", sessionKey: "shepherd", text: "again" }, proactiveDeps(friend))
    expect(outbound.record).toHaveBeenLastCalledWith(expect.objectContaining({ key: "chat_iMessage;-;alice@icloud.com" }))
  })

  it("sends proactively to a chat_identifier session key", async () => {
    const friendStore = {
      get: vi.fn().mockResolvedValue(makeFriend()),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
      hasAnyFriends: vi.fn(),
      listAll: vi.fn(),
    }

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.sendProactiveBlueBubblesMessageToSession({
      friendId: "friend-uuid-1",
      sessionKey: "chat_identifier:alice@icloud.com",
      text: "surface this now",
    }, {
      createClient: () => ({
        sendText: mocks.sendText,
        editMessage: mocks.editMessage,
        setTyping: mocks.setTyping,
        markChatRead: mocks.markChatRead,
        checkHealth: mocks.checkHealth,
        repairEvent: mocks.repairEvent,
        getMessageText: mocks.getMessageText,
      }),
      createFriendStore: () => friendStore as any,
    })

    expect(result).toEqual({ delivered: true })
    expect(mocks.sendText).toHaveBeenCalledWith(expect.objectContaining({
      chat: expect.objectContaining({
        chatIdentifier: "alice@icloud.com",
        sessionKey: "chat_identifier:alice@icloud.com",
      }),
      text: "surface this now",
    }))
  })

  it("falls back to the friend's iMessage handle when chat_identifier is blank", async () => {
    const friendStore = {
      get: vi.fn().mockResolvedValue(makeFriend()),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
      hasAnyFriends: vi.fn(),
      listAll: vi.fn(),
    }

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.sendProactiveBlueBubblesMessageToSession({
      friendId: "friend-uuid-1",
      sessionKey: "chat_identifier:   ",
      text: "surface this now",
    }, {
      createClient: () => ({
        sendText: mocks.sendText,
        editMessage: mocks.editMessage,
        setTyping: mocks.setTyping,
        markChatRead: mocks.markChatRead,
        checkHealth: mocks.checkHealth,
        repairEvent: mocks.repairEvent,
        getMessageText: mocks.getMessageText,
      }),
      createFriendStore: () => friendStore as any,
    })

    expect(result).toEqual({ delivered: true })
    expect(mocks.sendText).toHaveBeenCalledWith(expect.objectContaining({
      chat: expect.objectContaining({
        chatIdentifier: "alice@icloud.com",
      }),
    }))
  })

  it("can proactively send with a chat guid even when no handle is available", async () => {
    const friendStore = {
      get: vi.fn().mockResolvedValue(makeFriend({ externalIds: [] })),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
      hasAnyFriends: vi.fn(),
      listAll: vi.fn(),
    }

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.sendProactiveBlueBubblesMessageToSession({
      friendId: "friend-uuid-1",
      sessionKey: "chat:opaque-guid",
      text: "surface this now",
    }, {
      createClient: () => ({
        sendText: mocks.sendText,
        editMessage: mocks.editMessage,
        setTyping: mocks.setTyping,
        markChatRead: mocks.markChatRead,
        checkHealth: mocks.checkHealth,
        repairEvent: mocks.repairEvent,
        getMessageText: mocks.getMessageText,
      }),
      createFriendStore: () => friendStore as any,
    })

    expect(result).toEqual({ delivered: true })
    expect(mocks.sendText).toHaveBeenCalledWith(expect.objectContaining({
      chat: expect.objectContaining({
        chatGuid: "opaque-guid",
        sessionKey: "chat:opaque-guid",
      }),
    }))
  })

  it("falls back to the friend's handle when a chat guid carries an empty identifier segment", async () => {
    const friendStore = {
      get: vi.fn().mockResolvedValue(makeFriend()),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
      hasAnyFriends: vi.fn(),
      listAll: vi.fn(),
    }

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.sendProactiveBlueBubblesMessageToSession({
      friendId: "friend-uuid-1",
      sessionKey: "chat:any;-;   ",
      text: "surface this now",
    }, {
      createClient: () => ({
        sendText: mocks.sendText,
        editMessage: mocks.editMessage,
        setTyping: mocks.setTyping,
        markChatRead: mocks.markChatRead,
        checkHealth: mocks.checkHealth,
        repairEvent: mocks.repairEvent,
        getMessageText: mocks.getMessageText,
      }),
      createFriendStore: () => friendStore as any,
    })

    expect(result).toEqual({ delivered: true })
    expect(mocks.sendText).toHaveBeenCalledWith(expect.objectContaining({
      chat: expect.objectContaining({
        chatGuid: "any;-;",
        chatIdentifier: "alice@icloud.com",
      }),
    }))
  })

  it("skips proactive delivery when no routing target can be derived", async () => {
    const friendStore = {
      get: vi.fn().mockResolvedValue(makeFriend({ externalIds: [] })),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
      hasAnyFriends: vi.fn(),
      listAll: vi.fn(),
    }

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.sendProactiveBlueBubblesMessageToSession({
      friendId: "friend-uuid-1",
      sessionKey: "session",
      text: "surface this now",
    }, {
      createClient: () => ({
        sendText: mocks.sendText,
        editMessage: mocks.editMessage,
        setTyping: mocks.setTyping,
        markChatRead: mocks.markChatRead,
        checkHealth: mocks.checkHealth,
        repairEvent: mocks.repairEvent,
        getMessageText: mocks.getMessageText,
      }),
      createFriendStore: () => friendStore as any,
    })

    expect(result).toEqual({ delivered: false, reason: "missing_target" })
    expect(mocks.sendText).not.toHaveBeenCalled()
  })

  it("skips proactive delivery when a chat session key has no guid payload", async () => {
    const friendStore = {
      get: vi.fn().mockResolvedValue(makeFriend()),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
      hasAnyFriends: vi.fn(),
      listAll: vi.fn(),
    }

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.sendProactiveBlueBubblesMessageToSession({
      friendId: "friend-uuid-1",
      sessionKey: "chat:   ",
      text: "surface this now",
    }, {
      createClient: () => ({
        sendText: mocks.sendText,
        editMessage: mocks.editMessage,
        setTyping: mocks.setTyping,
        markChatRead: mocks.markChatRead,
        checkHealth: mocks.checkHealth,
        repairEvent: mocks.repairEvent,
        getMessageText: mocks.getMessageText,
      }),
      createFriendStore: () => friendStore as any,
    })

    expect(result).toEqual({ delivered: false, reason: "missing_target" })
    expect(mocks.sendText).not.toHaveBeenCalled()
  })

  it("skips proactive delivery when the friend cannot be found", async () => {
    const friendStore = {
      get: vi.fn().mockResolvedValue(null),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
      hasAnyFriends: vi.fn(),
      listAll: vi.fn(),
    }

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.sendProactiveBlueBubblesMessageToSession({
      friendId: "missing-friend",
      sessionKey: "chat:any;-;alice@icloud.com",
      text: "surface this now",
    }, {
      createClient: () => ({
        sendText: mocks.sendText,
        editMessage: mocks.editMessage,
        setTyping: mocks.setTyping,
        markChatRead: mocks.markChatRead,
        checkHealth: mocks.checkHealth,
        repairEvent: mocks.repairEvent,
        getMessageText: mocks.getMessageText,
      }),
      createFriendStore: () => friendStore as any,
    })

    expect(result).toEqual({ delivered: false, reason: "friend_not_found" })
    expect(mocks.sendText).not.toHaveBeenCalled()
  })

  it("skips proactive delivery when the friend store throws", async () => {
    const friendStore = {
      get: vi.fn().mockRejectedValue(new Error("store blew up")),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
      hasAnyFriends: vi.fn(),
      listAll: vi.fn(),
    }

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.sendProactiveBlueBubblesMessageToSession({
      friendId: "missing-friend",
      sessionKey: "chat:any;-;alice@icloud.com",
      text: "surface this now",
    }, {
      createClient: () => ({
        sendText: mocks.sendText,
        editMessage: mocks.editMessage,
        setTyping: mocks.setTyping,
        markChatRead: mocks.markChatRead,
        checkHealth: mocks.checkHealth,
        repairEvent: mocks.repairEvent,
        getMessageText: mocks.getMessageText,
      }),
      createFriendStore: () => friendStore as any,
    })

    expect(result).toEqual({ delivered: false, reason: "friend_not_found" })
    expect(mocks.sendText).not.toHaveBeenCalled()
  })

  it("skips proactive delivery when trust level is not allowed", async () => {
    const friendStore = {
      get: vi.fn().mockResolvedValue(makeFriend({ trustLevel: "stranger" })),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
      hasAnyFriends: vi.fn(),
      listAll: vi.fn(),
    }

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.sendProactiveBlueBubblesMessageToSession({
      friendId: "friend-uuid-1",
      sessionKey: "chat:any;-;alice@icloud.com",
      text: "surface this now",
    }, {
      createClient: () => ({
        sendText: mocks.sendText,
        editMessage: mocks.editMessage,
        setTyping: mocks.setTyping,
        markChatRead: mocks.markChatRead,
        checkHealth: mocks.checkHealth,
        repairEvent: mocks.repairEvent,
        getMessageText: mocks.getMessageText,
      }),
      createFriendStore: () => friendStore as any,
    })

    expect(result).toEqual({ delivered: false, reason: "trust_skip" })
    expect(mocks.sendText).not.toHaveBeenCalled()
  })

  it("allows explicit cross-chat delivery to a group session when the asking chat is trusted even if the target record is only acquaintance", async () => {
    const friendStore = {
      get: vi.fn().mockResolvedValue(makeFriend({
        id: "group-uuid",
        name: "Project Group",
        trustLevel: "acquaintance",
        externalIds: [
          { provider: "imessage-handle", externalId: "group:any;+;project-group-123", linkedAt: "2026-01-01" },
        ],
      })),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
      hasAnyFriends: vi.fn(),
      listAll: vi.fn(),
    }

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.sendProactiveBlueBubblesMessageToSession({
      friendId: "group-uuid",
      sessionKey: "chat:any;+;project-group-123",
      text: "tell the group the plan changed",
      intent: "explicit_cross_chat",
      authorizingSession: {
        friendId: "friend-uuid-1",
        channel: "bluebubbles",
        key: "chat:any;-;ari@icloud.com",
        trustLevel: "friend",
      },
    } as any, {
      createClient: () => ({
        sendText: mocks.sendText,
        editMessage: mocks.editMessage,
        setTyping: mocks.setTyping,
        markChatRead: mocks.markChatRead,
        checkHealth: mocks.checkHealth,
        repairEvent: mocks.repairEvent,
        getMessageText: mocks.getMessageText,
      }),
      createFriendStore: () => friendStore as any,
    })

    expect(result).toEqual({ delivered: true })
    expect(mocks.sendText).toHaveBeenCalledWith(expect.objectContaining({
      chat: expect.objectContaining({
        chatGuid: "any;+;project-group-123",
        sessionKey: "chat:any;+;project-group-123",
        isGroup: true,
      }),
      text: "tell the group the plan changed",
    }))
  })

  it("uses the persisted BlueBubbles session filename key when explicitly sending to an active group chat", async () => {
    const friendStore = {
      get: vi.fn().mockResolvedValue(makeFriend({
        id: "group-uuid",
        name: "Project Group",
        trustLevel: "acquaintance",
        externalIds: [
          { provider: "imessage-handle", externalId: "group:any;+;project-group-123", linkedAt: "2026-01-01" },
        ],
      })),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
      hasAnyFriends: vi.fn(),
      listAll: vi.fn(),
    }

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.sendProactiveBlueBubblesMessageToSession({
      friendId: "group-uuid",
      sessionKey: "chat_any;+;project-group-123",
      text: "tell the active group this came from a stored session key",
      intent: "explicit_cross_chat",
      authorizingSession: {
        friendId: "friend-uuid-1",
        channel: "bluebubbles",
        key: "chat:any;-;ari@icloud.com",
        trustLevel: "friend",
      },
    } as any, {
      createClient: () => ({
        sendText: mocks.sendText,
        editMessage: mocks.editMessage,
        setTyping: mocks.setTyping,
        markChatRead: mocks.markChatRead,
        checkHealth: mocks.checkHealth,
        repairEvent: mocks.repairEvent,
        getMessageText: mocks.getMessageText,
      }),
      createFriendStore: () => friendStore as any,
    })

    expect(result).toEqual({ delivered: true })
    expect(mocks.sendText).toHaveBeenCalledWith(expect.objectContaining({
      chat: expect.objectContaining({
        chatGuid: "any;+;project-group-123",
        chatIdentifier: "project-group-123",
        sessionKey: "chat_any;+;project-group-123",
        isGroup: true,
      }),
      text: "tell the active group this came from a stored session key",
    }))
  })

  it("normalizes persisted BlueBubbles chat_identifier session keys for explicit delivery", async () => {
    const friendStore = {
      get: vi.fn().mockResolvedValue(makeFriend({
        id: "friend-uuid-2",
        name: "Jordan",
        trustLevel: "friend",
        externalIds: [
          { provider: "imessage-handle", externalId: "jordan@icloud.com", linkedAt: "2026-01-01" },
        ],
      })),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
      hasAnyFriends: vi.fn(),
      listAll: vi.fn(),
    }

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.sendProactiveBlueBubblesMessageToSession({
      friendId: "friend-uuid-2",
      sessionKey: "chat_identifier_jordan@icloud.com",
      text: "ping Jordan through the stored chat identifier",
      intent: "explicit_cross_chat",
      authorizingSession: {
        friendId: "friend-uuid-1",
        channel: "bluebubbles",
        key: "chat:any;-;ari@icloud.com",
        trustLevel: "friend",
      },
    } as any, {
      createClient: () => ({
        sendText: mocks.sendText,
        editMessage: mocks.editMessage,
        setTyping: mocks.setTyping,
        markChatRead: mocks.markChatRead,
        checkHealth: mocks.checkHealth,
        repairEvent: mocks.repairEvent,
        getMessageText: mocks.getMessageText,
      }),
      createFriendStore: () => friendStore as any,
    })

    expect(result).toEqual({ delivered: true })
    expect(mocks.sendText).toHaveBeenCalledWith(expect.objectContaining({
      chat: expect.objectContaining({
        chatIdentifier: "jordan@icloud.com",
        sessionKey: "chat_identifier_jordan@icloud.com",
        isGroup: false,
      }),
      text: "ping Jordan through the stored chat identifier",
    }))
  })

  it("falls back to the friend's iMessage handle when a persisted chat_identifier filename key is blank", async () => {
    const friendStore = {
      get: vi.fn().mockResolvedValue(makeFriend()),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
      hasAnyFriends: vi.fn(),
      listAll: vi.fn(),
    }

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.sendProactiveBlueBubblesMessageToSession({
      friendId: "friend-uuid-1",
      sessionKey: "chat_identifier_   ",
      text: "use the fallback handle from the friend record",
    }, {
      createClient: () => ({
        sendText: mocks.sendText,
        editMessage: mocks.editMessage,
        setTyping: mocks.setTyping,
        markChatRead: mocks.markChatRead,
        checkHealth: mocks.checkHealth,
        repairEvent: mocks.repairEvent,
        getMessageText: mocks.getMessageText,
      }),
      createFriendStore: () => friendStore as any,
    })

    expect(result).toEqual({ delivered: true })
    expect(mocks.sendText).toHaveBeenCalledWith(expect.objectContaining({
      chat: expect.objectContaining({
        chatIdentifier: "alice@icloud.com",
        sessionKey: "chat_identifier_   ",
      }),
      text: "use the fallback handle from the friend record",
    }))
  })

  it("requires a trusted authorizing session for explicit cross-chat delivery into acquaintance chats", async () => {
    const friendStore = {
      get: vi.fn().mockResolvedValue(makeFriend({
        id: "group-uuid",
        name: "Project Group",
        trustLevel: "acquaintance",
        externalIds: [
          { provider: "imessage-handle", externalId: "group:any;+;project-group-123", linkedAt: "2026-01-01" },
        ],
      })),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
      hasAnyFriends: vi.fn(),
      listAll: vi.fn(),
    }

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.sendProactiveBlueBubblesMessageToSession({
      friendId: "group-uuid",
      sessionKey: "chat:any;+;project-group-123",
      text: "this should not send without a trusted asking chat",
      intent: "explicit_cross_chat",
    } as any, {
      createClient: () => ({
        sendText: mocks.sendText,
        editMessage: mocks.editMessage,
        setTyping: mocks.setTyping,
        markChatRead: mocks.markChatRead,
        checkHealth: mocks.checkHealth,
        repairEvent: mocks.repairEvent,
        getMessageText: mocks.getMessageText,
      }),
      createFriendStore: () => friendStore as any,
    })

    expect(result).toEqual({ delivered: false, reason: "trust_skip" })
    expect(mocks.sendText).not.toHaveBeenCalled()
  })

  it("treats undefined trust level as disallowed for proactive delivery", async () => {
    const friend = makeFriend()
    delete friend.trustLevel
    const friendStore = {
      get: vi.fn().mockResolvedValue(friend),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
      hasAnyFriends: vi.fn(),
      listAll: vi.fn(),
    }

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.sendProactiveBlueBubblesMessageToSession({
      friendId: "friend-uuid-1",
      sessionKey: "chat:any;-;alice@icloud.com",
      text: "surface this now",
    }, {
      createClient: () => ({
        sendText: mocks.sendText,
        editMessage: mocks.editMessage,
        setTyping: mocks.setTyping,
        markChatRead: mocks.markChatRead,
        checkHealth: mocks.checkHealth,
        repairEvent: mocks.repairEvent,
        getMessageText: mocks.getMessageText,
      }),
      createFriendStore: () => friendStore as any,
    })

    expect(result).toEqual({ delivered: false, reason: "trust_skip" })
    expect(mocks.sendText).not.toHaveBeenCalled()
  })

  it("returns send_error when proactive BlueBubbles delivery fails", async () => {
    const friendStore = {
      get: vi.fn().mockResolvedValue(makeFriend()),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
      hasAnyFriends: vi.fn(),
      listAll: vi.fn(),
    }
    mocks.sendText.mockReset().mockRejectedValue(new Error("bb down"))

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.sendProactiveBlueBubblesMessageToSession({
      friendId: "friend-uuid-1",
      sessionKey: "chat:any;-;alice@icloud.com",
      text: "surface this now",
    }, {
      createClient: () => ({
        sendText: mocks.sendText,
        editMessage: mocks.editMessage,
        setTyping: mocks.setTyping,
        markChatRead: mocks.markChatRead,
        checkHealth: mocks.checkHealth,
        repairEvent: mocks.repairEvent,
        getMessageText: mocks.getMessageText,
      }),
      createFriendStore: () => friendStore as any,
    })

    expect(result).toEqual({ delivered: false, reason: "send_error" })
  })

  it("says a proactive BlueBubbles send may have gone out only when the server got it and did not refuse it", async () => {
    const friendStore = {
      get: vi.fn().mockResolvedValue(makeFriend()),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
      hasAnyFriends: vi.fn(),
      listAll: vi.fn(),
    }
    const { BlueBubblesSendError } = await import("../../../senses/bluebubbles/client")
    const bluebubbles = await import("../../../senses/bluebubbles")
    const sendWith = async (error: unknown) => {
      mocks.sendText.mockReset().mockRejectedValue(error)
      return bluebubbles.sendProactiveBlueBubblesMessageToSession({
        friendId: "friend-uuid-1",
        sessionKey: "chat:any;-;alice@icloud.com",
        text: "surface this now",
      }, {
        createClient: () => ({
          sendText: mocks.sendText,
          editMessage: mocks.editMessage,
          setTyping: mocks.setTyping,
          markChatRead: mocks.markChatRead,
          checkHealth: mocks.checkHealth,
          repairEvent: mocks.repairEvent,
          getMessageText: mocks.getMessageText,
        }),
        createFriendStore: () => friendStore as any,
      })
    }
    const sendError = (httpStatus: number | null, transportInvoked: boolean) =>
      new BlueBubblesSendError({ message: "send failed", httpStatus, errorCode: httpStatus ? `http_${httpStatus}` : "timeout", transportInvoked })

    expect(await sendWith(sendError(null, true))).toEqual({ delivered: false, reason: "send_error", delivery: { state: "unknown" } })
    expect(await sendWith(sendError(503, true))).toEqual({ delivered: false, reason: "send_error", delivery: { state: "unknown" } })
    expect(await sendWith(sendError(400, true))).toEqual({ delivered: false, reason: "send_error" })
    expect(await sendWith(sendError(null, false))).toEqual({ delivered: false, reason: "send_error" })
  })

  it("records a proactive send that timed out as sent once it shows up in the chat, so the agent doesn't send it again", async () => {
    const friendStore = { get: vi.fn().mockResolvedValue(makeFriend()), put: vi.fn(), delete: vi.fn(), findByExternalId: vi.fn(), hasAnyFriends: vi.fn(), listAll: vi.fn() }
    const { BlueBubblesSendError } = await import("../../../senses/bluebubbles/client")
    const bluebubbles = await import("../../../senses/bluebubbles")
    const chat = { chatGuid: "any;-;alice@icloud.com", chatIdentifier: "alice@icloud.com", isGroup: false, sessionKey: "chat:any;-;alice@icloud.com", sendTarget: { kind: "chat_guid", value: "any;-;alice@icloud.com" } }
    const sentLater = (text: string, fromMe = true) => ({ kind: "message", fromMe, text, timestamp: Date.now() + 60_000, messageGuid: "arrived-guid", chat })
    const listRecentMessages = vi.fn()
      .mockResolvedValueOnce([sentLater("surface this now", false), sentLater("something else")])
      .mockRejectedValueOnce(new Error("BlueBubbles busy"))
      .mockResolvedValueOnce([sentLater("  surface   this now ")])
    const waitMs = vi.fn(async () => undefined)
    outbound.record.mockClear()
    mocks.sendText.mockReset().mockRejectedValue(new BlueBubblesSendError({ message: "timed out", httpStatus: null, errorCode: "timeout", transportInvoked: true }))
    const result = await bluebubbles.sendProactiveBlueBubblesMessageToSession({ friendId: "friend-uuid-1", sessionKey: "chat:any;-;alice@icloud.com", text: "surface this now" }, {
      createClient: () => ({ sendText: mocks.sendText, editMessage: mocks.editMessage, setTyping: mocks.setTyping, markChatRead: mocks.markChatRead, checkHealth: mocks.checkHealth, repairEvent: mocks.repairEvent, getMessageText: mocks.getMessageText, listRecentMessages }),
      createFriendStore: () => friendStore as any,
      waitMs,
    })
    expect(result).toEqual({ delivered: false, reason: "send_error", delivery: { state: "unknown" } })
    await vi.waitFor(() => expect(outbound.record).toHaveBeenCalledWith(expect.objectContaining({ content: "surface this now", channel: "bluebubbles" })))
    expect(listRecentMessages).toHaveBeenCalledTimes(3)
    expect(listRecentMessages).toHaveBeenCalledWith({ chatGuid: "any;-;alice@icloud.com", limit: 25 })
    expect(waitMs).toHaveBeenCalledWith(30_000)
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({ event: "senses.bluebubbles_proactive_send_arrived", meta: expect.objectContaining({ messageGuid: "arrived-guid", checks: 3 }) }))
  })

  it("says so when a proactive send that timed out never shows up in the chat, and looks only where it can", async () => {
    const friendStore = { get: vi.fn().mockResolvedValue(makeFriend()), put: vi.fn(), delete: vi.fn(), findByExternalId: vi.fn(), hasAnyFriends: vi.fn(), listAll: vi.fn() }
    const { BlueBubblesSendError } = await import("../../../senses/bluebubbles/client")
    const bluebubbles = await import("../../../senses/bluebubbles")
    const listRecentMessages = vi.fn().mockResolvedValue([])
    const client = { sendText: mocks.sendText, editMessage: mocks.editMessage, setTyping: mocks.setTyping, markChatRead: mocks.markChatRead, checkHealth: mocks.checkHealth, repairEvent: mocks.repairEvent, getMessageText: mocks.getMessageText }
    outbound.record.mockClear()
    mocks.sendText.mockReset().mockRejectedValue(new BlueBubblesSendError({ message: "timed out", httpStatus: null, errorCode: "timeout", transportInvoked: true }))
    await bluebubbles.sendProactiveBlueBubblesMessageToSession({ friendId: "friend-uuid-1", sessionKey: "chat:any;-;alice@icloud.com", text: "surface this now" }, {
      createClient: () => ({ ...client, listRecentMessages }), createFriendStore: () => friendStore as any, waitMs: async () => undefined,
    })
    await vi.waitFor(() => expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({ event: "senses.bluebubbles_proactive_send_not_seen", meta: expect.objectContaining({ checks: 10 }) })))
    expect(listRecentMessages).toHaveBeenCalledTimes(10)
    expect(outbound.record).not.toHaveBeenCalled()

    // A client that can't list a chat's messages, or a chat with no GUID, isn't looked in.
    const waitMs = vi.fn(async () => undefined)
    await bluebubbles.sendProactiveBlueBubblesMessageToSession({ friendId: "friend-uuid-1", sessionKey: "chat:any;-;alice@icloud.com", text: "surface this now" }, {
      createClient: () => client, createFriendStore: () => friendStore as any, waitMs,
    })
    await bluebubbles.sendProactiveBlueBubblesMessageToSession({ friendId: "friend-uuid-1", sessionKey: "alice@icloud.com", text: "surface this now" }, {
      createClient: () => ({ ...client, listRecentMessages }), createFriendStore: () => friendStore as any, waitMs,
    })
    expect(waitMs).not.toHaveBeenCalled()
  })

  it("stringifies non-Error proactive BlueBubbles send failures", async () => {
    const friendStore = {
      get: vi.fn().mockResolvedValue(makeFriend()),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
      hasAnyFriends: vi.fn(),
      listAll: vi.fn(),
    }
    mocks.sendText.mockReset().mockRejectedValue("bb string fail")

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.sendProactiveBlueBubblesMessageToSession({
      friendId: "friend-uuid-1",
      sessionKey: "chat:any;-;alice@icloud.com",
      text: "surface this now",
    }, {
      createClient: () => ({
        sendText: mocks.sendText,
        editMessage: mocks.editMessage,
        setTyping: mocks.setTyping,
        markChatRead: mocks.markChatRead,
        checkHealth: mocks.checkHealth,
        repairEvent: mocks.repairEvent,
        getMessageText: mocks.getMessageText,
      }),
      createFriendStore: () => friendStore as any,
    })

    expect(result).toEqual({ delivered: false, reason: "send_error" })
  })

  it("blocks proactive send when text contains internal content (heartbeat check-in)", async () => {
    const friendStore = {
      get: vi.fn().mockResolvedValue(makeFriend()),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
      hasAnyFriends: vi.fn(),
      listAll: vi.fn(),
    }

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.sendProactiveBlueBubblesMessageToSession({
      friendId: "friend-uuid-1",
      sessionKey: "chat:any;-;alice@icloud.com",
      text: "heartbeat check-in: same state, nothing new",
    }, {
      createClient: () => ({
        sendText: mocks.sendText,
        editMessage: mocks.editMessage,
        setTyping: mocks.setTyping,
        markChatRead: mocks.markChatRead,
        checkHealth: mocks.checkHealth,
        repairEvent: mocks.repairEvent,
        getMessageText: mocks.getMessageText,
      }),
      createFriendStore: () => friendStore as any,
    })

    expect(result).toEqual({ delivered: false, reason: "internal_content_blocked" })
    expect(mocks.sendText).not.toHaveBeenCalled()
  })

  it("blocks proactive send before friend lookup when text contains internal meta markers", async () => {
    const friendStoreGet = vi.fn().mockResolvedValue(makeFriend())
    const friendStore = {
      get: friendStoreGet,
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
      hasAnyFriends: vi.fn(),
      listAll: vi.fn(),
    }

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.sendProactiveBlueBubblesMessageToSession({
      friendId: "friend-uuid-1",
      sessionKey: "chat:any;-;alice@icloud.com",
      text: "[surfaced from inner dialog] surfaced reflection that should not leak",
    }, {
      createClient: () => ({
        sendText: mocks.sendText,
        editMessage: mocks.editMessage,
        setTyping: mocks.setTyping,
        markChatRead: mocks.markChatRead,
        checkHealth: mocks.checkHealth,
        repairEvent: mocks.repairEvent,
        getMessageText: mocks.getMessageText,
      }),
      createFriendStore: () => friendStore as any,
    })

    expect(result).toEqual({ delivered: false, reason: "blocked_meta_content" })
    expect(mocks.sendText).not.toHaveBeenCalled()
    expect(friendStoreGet).not.toHaveBeenCalled()
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(
      expect.objectContaining({
        level: "warn",
        event: "senses.bluebubbles_meta_blocked",
        meta: expect.objectContaining({ site: "proactive" }),
      }),
    )
  })

  it("allows proactive send for normal prose mentioning private-runtime concepts in plain text", async () => {
    const friendStore = {
      get: vi.fn().mockResolvedValue(makeFriend()),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
      hasAnyFriends: vi.fn(),
      listAll: vi.fn(),
    }

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.sendProactiveBlueBubblesMessageToSession({
      friendId: "friend-uuid-1",
      sessionKey: "chat:any;-;alice@icloud.com",
      text: "hey, just thinking of you",
    }, {
      createClient: () => ({
        sendText: mocks.sendText,
        editMessage: mocks.editMessage,
        setTyping: mocks.setTyping,
        markChatRead: mocks.markChatRead,
        checkHealth: mocks.checkHealth,
        repairEvent: mocks.repairEvent,
        getMessageText: mocks.getMessageText,
      }),
      createFriendStore: () => friendStore as any,
    })

    expect(result).toEqual({ delivered: true })
    expect(mocks.sendText).toHaveBeenCalledWith(expect.objectContaining({
      text: "hey, just thinking of you",
    }))
  })
})

describe("BlueBubbles semantic lifecycle coverage", () => {
  beforeEach(() => {
    vi.resetModules()
    resetMocks()
    mocks.getAgentRoot.mockReturnValue(makeTempDir())
  })

  afterEach(() => {
    vi.useRealTimers()
    vi.restoreAllMocks()
    for (const dir of tempDirs.splice(0)) {
      fs.rmSync(dir, { recursive: true, force: true })
    }
  })

  it("allocates missing-time reaction coordinates without target enrichment", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    const client = {
      sendText: mocks.sendText,
      editMessage: mocks.editMessage,
      setTyping: mocks.setTyping,
      markChatRead: mocks.markChatRead,
      checkHealth: mocks.checkHealth,
      listRecentMessages: mocks.listRecentMessages,
      repairEvent: mocks.repairEvent,
      getMessageText: mocks.getMessageText,
    }
    const payload = {
      ...reactionPayload,
      data: {
        ...reactionPayload.data,
        guid: "REACTION-WITHOUT-EFFECTIVE-TIME",
        dateCreated: undefined,
      },
    }

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(payload, {
      createClient: () => client as any,
    })

    expect(mocks.allocateSemanticCoordinate).toHaveBeenCalledWith(
      "testagent",
      expect.objectContaining({ canonicalAction: "add" }),
    )
    expect(mocks.writeSemanticCapture).toHaveBeenCalledWith(
      "testagent",
      expect.objectContaining({
        event: expect.objectContaining({
          targetAuthorship: null,
          effectiveAt: null,
        }),
      }),
    )
  })

  it("timestamps reaction capture before asynchronous coordinate allocation", async () => {
    vi.useFakeTimers({ toFake: ["Date"] })
    vi.setSystemTime(new Date("2026-08-13T10:00:00.100Z"))
    const allocationRelease = createDeferred<void>()
    const defaultAllocate = mocks.allocateSemanticCoordinate.getMockImplementation()!
    mocks.allocateSemanticCoordinate.mockImplementationOnce(async (...args: any[]) => {
      await allocationRelease.promise
      return defaultAllocate(...args)
    })
    const payload = {
      ...reactionPayload,
      data: {
        ...reactionPayload.data,
        guid: "REACTION-CAPTURED-BEFORE-COORDINATE-AWAIT",
        dateCreated: undefined,
      },
    }

    const bluebubbles = await import("../../../senses/bluebubbles")
    const handling = bluebubbles.handleBlueBubblesEvent(payload)
    expect(mocks.allocateSemanticCoordinate).toHaveBeenCalledTimes(1)
    vi.setSystemTime(new Date("2026-08-13T10:00:00.900Z"))
    allocationRelease.resolve()
    await handling

    expect(mocks.writeSemanticCapture).toHaveBeenCalledWith(
      "testagent",
      expect.objectContaining({
        capturedAt: "2026-08-13T10:00:00.100Z",
        observationEpoch: expect.stringMatching(
          /^2026-08-13T10:00:00\.100Z\/[0-9a-f-]{36}$/,
        ),
        observationOrdinal: expect.any(Number),
      }),
    )
  })

  it("keeps missing-target coordinate candidates audit-only without allocating", async () => {
    const payload = {
      ...reactionPayload,
      data: {
        ...reactionPayload.data,
        guid: "REACTION-WITHOUT-TARGET-OR-EFFECTIVE-TIME",
        associatedMessageGuid: undefined,
        dateCreated: undefined,
      },
    }
    const bluebubbles = await import("../../../senses/bluebubbles")

    await expect(bluebubbles.handleBlueBubblesEvent(payload)).resolves.toEqual({
      handled: true,
      notifiedAgent: false,
      kind: "mutation",
      reason: "ignored",
    })
    expect(mocks.allocateSemanticCoordinate).not.toHaveBeenCalled()
    expect(mocks.acquireSemanticClaim).not.toHaveBeenCalled()
  })

  it("keeps actorless current ingress audit-only in direct and webhook handling", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    const actorlessPayload = {
      type: "new-message",
      data: {
        guid: "ACTORLESS-CURRENT-INGRESS",
        text: "routing metadata is not an actor",
        dateCreated: Date.now(),
        isFromMe: false,
        chats: [{ guid: "chat-guid-only", style: 45 }],
      },
    }

    const bluebubbles = await import("../../../senses/bluebubbles")
    await expect(bluebubbles.handleBlueBubblesEvent(actorlessPayload)).resolves.toEqual({
      handled: true,
      notifiedAgent: false,
      kind: "message",
      reason: "ignored",
    })

    const handler = bluebubbles.createBlueBubblesWebhookHandler()
    const req = createMockRequest(
      "POST",
      "/bluebubbles-webhook?password=secret-token",
      actorlessPayload,
    )
    const res = createMockResponse()
    await handler(req as any, res.res as any)
    await res.done

    expect(res.res.statusCode).toBe(200)
    expect(JSON.parse(res.getBody())).toEqual({
      handled: true,
      notifiedAgent: false,
      kind: "message",
      queued: false,
      reason: "ignored",
    })
    expect(mocks.acquireSemanticClaim).not.toHaveBeenCalled()
    expect(mocks.repairEvent).not.toHaveBeenCalled()
    expect(mocks.runAgent).not.toHaveBeenCalled()
  })

  it("returns the retryable webhook contract for non-Error semantic capture failures", async () => {
    mocks.writeSemanticCapture.mockImplementationOnce(() => {
      throw "capture disk unavailable"
    })
    const bluebubbles = await import("../../../senses/bluebubbles")
    const handler = bluebubbles.createBlueBubblesWebhookHandler()
    const req = createMockRequest(
      "POST",
      "/bluebubbles-webhook?password=secret-token",
      dmTopLevelPayload,
    )
    const res = createMockResponse()

    await handler(req as any, res.res as any)
    await res.done

    expect(res.res.statusCode).toBe(503)
    expect(res.getHeader("content-type")).toBe("application/json")
    expect(res.getBody()).toBe('{"ok":false,"error":"semantic_capture_failed"}')
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_webhook_error",
      meta: expect.objectContaining({ reason: "capture disk unavailable" }),
    }))
  })

  it("keeps ownership live when accepted transport cannot publish its handled receipt", async () => {
    mocks.writeSemanticHandled.mockReturnValueOnce("semantic_handled_collision")
    const bluebubbles = await import("../../../senses/bluebubbles")

    await expect(bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload))
      .rejects.toThrow("semantic_handled_collision")

    expect(mocks.releaseSemanticClaim).not.toHaveBeenCalled()
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_terminal_receipt_failed",
    }))
  })

  it("keeps ownership live when an observed-only turn cannot publish its handled receipt", async () => {
    mocks.handleInboundTurn.mockResolvedValueOnce({ gateResult: { allowed: true } })
    mocks.writeSemanticHandled.mockReturnValueOnce("semantic_handled_collision")
    const bluebubbles = await import("../../../senses/bluebubbles")

    await expect(bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload))
      .rejects.toThrow("semantic_handled_collision")

    expect(mocks.releaseSemanticClaim).not.toHaveBeenCalled()
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_terminal_receipt_failed",
      meta: expect.objectContaining({ outcome: "message_observed" }),
    }))
  })

  it("retains ownership and reports a non-Error terminal receipt failure after acceptance", async () => {
    mocks.writeSemanticHandled.mockImplementationOnce(() => {
      throw "receipt string failure"
    })
    const bluebubbles = await import("../../../senses/bluebubbles")

    await expect(bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload))
      .rejects.toBe("receipt string failure")

    expect(mocks.releaseSemanticClaim).not.toHaveBeenCalled()
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_terminal_receipt_failed",
      meta: expect.objectContaining({ reason: "receipt string failure" }),
    }))
  })

  it("keeps actorless catch-up audit-only and leaves claim timeouts pending", async () => {
    const tempAgentRoot = makeTempDir()
    const { getAgentRoot } = await import("../../../heart/identity")
    vi.mocked(getAgentRoot).mockReturnValue(tempAgentRoot)
    const actorless = makeCatchUpMessage({
      messageGuid: "CATCHUP-ACTORLESS",
      timestamp: Date.now(),
    })
    actorless.sender.observed = false
    mocks.listRecentMessages.mockResolvedValueOnce([actorless])
    const previousState = {
      upstreamStatus: "error" as const,
      detail: "previous outage",
      lastCheckedAt: new Date().toISOString(),
      pendingRecoveryCount: 0,
    }
    const bluebubbles = await import("../../../senses/bluebubbles")

    await expect(bluebubbles.catchUpMissedBlueBubblesMessages({}, previousState)).resolves.toEqual({
      inspected: 1,
      recovered: 0,
      skipped: 1,
      failed: 0,
    })
    expect(mocks.acquireSemanticClaim).not.toHaveBeenCalled()

    mocks.listRecentMessages.mockResolvedValueOnce([makeCatchUpMessage({
      messageGuid: "CATCHUP-CLAIM-TIMEOUT",
      timestamp: Date.now() - 1_000,
    })])
    mocks.acquireSemanticClaim.mockResolvedValueOnce({
      status: "timeout",
      code: "semantic_claim_timeout",
    })

    await expect(bluebubbles.catchUpMissedBlueBubblesMessages({}, previousState)).resolves.toEqual({
      inspected: 1,
      recovered: 0,
      skipped: 0,
      failed: 0,
    })
    expect(mocks.repairEvent).not.toHaveBeenCalled()
  })

  it("skips pre-cutover semantic captures before claim acquisition", async () => {
    const capture = await makeStoredSemanticCapture(dmTopLevelPayload, {
      capturedAt: "2026-07-29T23:59:59.999Z",
    })
    mocks.listPendingSemanticCaptures.mockReturnValue([capture])
    const bluebubbles = await import("../../../senses/bluebubbles")

    await expect(bluebubbles.recoverCapturedBlueBubblesInboundMessages()).resolves.toEqual({
      recovered: 0,
      skipped: 1,
      failed: 0,
    })
    expect(mocks.acquireSemanticClaim).not.toHaveBeenCalled()
  })

  it("keeps incomplete routing pending when repair cannot restore coordinates", async () => {
    const missingSessionBase = await makeStoredSemanticCapture({
      ...dmTopLevelPayload,
      data: { ...dmTopLevelPayload.data, guid: "CAPTURE-MISSING-SESSION" },
    })
    const missingChatBase = await makeStoredSemanticCapture({
      ...dmTopLevelPayload,
      data: { ...dmTopLevelPayload.data, guid: "CAPTURE-MISSING-CHAT" },
    })
    const missingGuidBase = await makeStoredSemanticCapture({
      ...dmTopLevelPayload,
      data: { ...dmTopLevelPayload.data, guid: "CAPTURE-MISSING-EVENT-GUID" },
    })
    const opaqueSessionBase = await makeStoredSemanticCapture({
      ...dmTopLevelPayload,
      data: { ...dmTopLevelPayload.data, guid: "CAPTURE-OPAQUE-SESSION" },
    })
    mocks.listPendingSemanticCaptures.mockReturnValue([
      {
        ...missingSessionBase,
        event: { ...missingSessionBase.event, sessionKey: null },
      },
      {
        ...missingChatBase,
        event: { ...missingChatBase.event, chatGuid: null, chatIdentifier: null },
      },
      {
        ...missingGuidBase,
        event: { ...missingGuidBase.event, eventGuid: null },
      },
      {
        ...opaqueSessionBase,
        event: {
          ...opaqueSessionBase.event,
          sessionKey: "opaque-session",
          chatGuid: null,
          chatIdentifier: null,
        },
      },
    ])
    const bluebubbles = await import("../../../senses/bluebubbles")

    await expect(bluebubbles.recoverCapturedBlueBubblesInboundMessages()).resolves.toEqual({
      recovered: 0,
      skipped: 0,
      failed: 4,
    })
    expect(mocks.repairEvent).toHaveBeenCalledTimes(1)
    expect(mocks.repairEvent).toHaveBeenCalledWith(expect.objectContaining({
      messageGuid: "CAPTURE-MISSING-CHAT",
      requiresRepair: true,
    }))
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_capture_recovery_error",
      meta: expect.objectContaining({ reason: "semantic_capture_routing_invalid" }),
    }))
  })

  it("settles read and delivery captures without allowing repair to promote them into model work", async () => {
    const read = await makeStoredSemanticCapture({
      ...readPayload,
      data: { ...readPayload.data, guid: "AUDIT-READ-CANNOT-PROMOTE" },
    })
    const delivery = await makeStoredSemanticCapture({
      ...deliveryPayload,
      data: { ...deliveryPayload.data, guid: "AUDIT-DELIVERY-CANNOT-PROMOTE" },
    })
    mocks.listPendingSemanticCaptures.mockReturnValue([read, delivery])
    mocks.repairEvent.mockImplementation(async (event: any) => ({
      ...makeCatchUpMessage({
        messageGuid: event.messageGuid,
        text: "repair tried to promote audit state into a message",
      }),
      requiresRepair: false,
    }))
    const bluebubbles = await import("../../../senses/bluebubbles")

    const result = await bluebubbles.recoverCapturedBlueBubblesInboundMessages()

    expect(result).toEqual({ recovered: 0, skipped: 2, failed: 0 })
    expect(mocks.repairEvent).not.toHaveBeenCalled()
    expect(mocks.handleInboundTurn).not.toHaveBeenCalled()
    expect(mocks.runAgent).not.toHaveBeenCalled()
    expect(mocks.writeSemanticHandled.mock.calls.map((call: unknown[]) => call[1].outcome)).toEqual([
      "delivery_audit_only",
      "read_audit_only",
    ])
  })

  it("repairs a captured unknown route by message guid before starting recovered work", async () => {
    const capture = await makeStoredSemanticCapture({
      type: "new-message",
      data: {
        guid: "RECOVERABLE-UNKNOWN-ROUTE",
        text: "recover me by immutable guid",
        handle: { address: "casey@example.test", service: "iMessage" },
        attachments: [],
        dateCreated: 1772946889999,
        isFromMe: false,
        chats: [{}],
      },
    })
    expect(capture.event).toEqual(expect.objectContaining({
      eventGuid: "RECOVERABLE-UNKNOWN-ROUTE",
      sessionKey: "chat_identifier:unknown",
      chatGuid: null,
      chatIdentifier: null,
    }))
    // Keep the durable-capture fixture available to both the recovery call and
    // any health-sync snapshot still unwinding from an earlier server test.
    // A one-shot list mock lets that read-only snapshot consume the fixture.
    mocks.semanticCaptures.set(capture.keyHash, capture)
    mocks.repairEvent.mockImplementationOnce(async (event: any) => ({
      ...event,
      chat: {
        ...makeCatchUpMessage().chat,
        sessionKey: "chat:any;-;casey@example.test",
      },
      requiresRepair: false,
    }))
    const bluebubbles = await import("../../../senses/bluebubbles")

    const result = await bluebubbles.recoverCapturedBlueBubblesInboundMessages()

    expect(result).toEqual({ recovered: 1, skipped: 0, failed: 0 })
    expect(mocks.repairEvent).toHaveBeenCalledWith(expect.objectContaining({
      messageGuid: "RECOVERABLE-UNKNOWN-ROUTE",
      chat: expect.objectContaining({
        sessionKey: "chat_identifier:unknown",
        chatGuid: undefined,
        chatIdentifier: undefined,
        sendTarget: { kind: "chat_identifier", value: "unknown" },
      }),
      requiresRepair: true,
    }))
    expect(mocks.runAgent).toHaveBeenCalledTimes(1)
    expect(mocks.writeSemanticHandled).toHaveBeenCalledWith(
      "testagent",
      expect.objectContaining({ outcome: "message_completed" }),
    )
  })

  it("recovers a captured feedback reaction as a reaction turn", async () => {
    const capture = await makeStoredSemanticCapture({
      ...reactionPayload,
      data: {
        ...reactionPayload.data,
        guid: "RECOVERED-TRUSTED-FEEDBACK",
        associatedMessageType: "dislike",
      },
    }, { targetAuthorship: "agent" })
    mocks.listPendingSemanticCaptures.mockReturnValue([capture])
    mocks.findByExternalId.mockResolvedValueOnce({
      ...defaultFriendContext.friend,
      trustLevel: "friend",
    })
    mocks.getMessageText.mockResolvedValueOnce("the recovered agent reply")
    mocks.getMessageText.mockClear()
    mocks.findByExternalId.mockClear()
    mocks.runAgent.mockClear()
    const bluebubbles = await import("../../../senses/bluebubbles")

    const result = await bluebubbles.recoverCapturedBlueBubblesInboundMessages()

    expect(result).toEqual({ recovered: 1, skipped: 0, failed: 0 })
    expect(mocks.runAgent).toHaveBeenCalledTimes(1)
    expect(firstRunAgentOptions()).toEqual(expect.objectContaining({ isReactionSignal: true }))
    expect(JSON.stringify(firstRunAgentMessages())).toContain("disliked")
  })

  it("reconstructs every semantic event kind and nullable routing field before handling", async () => {
    const nullTextMessageBase = await makeStoredSemanticCapture({
      ...dmTopLevelPayload,
      data: { ...dmTopLevelPayload.data, guid: "RECOVERED-NULL-TEXT-MESSAGE" },
    })
    const reactionBase = await makeStoredSemanticCapture({
      ...reactionPayload,
      data: { ...reactionPayload.data, guid: "RECOVERED-REACTION" },
    }, { targetAuthorship: "agent" })
    const observedReaction = await makeStoredSemanticCapture({
      ...reactionPayload,
      data: { ...reactionPayload.data, guid: "RECOVERED-OBSERVED-REACTION" },
    }, { targetAuthorship: "agent" })
    const identifierEditBase = await makeStoredSemanticCapture({
      ...editPayload,
      data: { ...editPayload.data, guid: "RECOVERED-IDENTIFIER-EDIT", revision: "revision-1" },
    })
    const nullTextEditBase = await makeStoredSemanticCapture({
      ...editPayload,
      data: { ...editPayload.data, guid: "RECOVERED-NULL-TEXT-EDIT" },
    })
    const unsend = await makeStoredSemanticCapture({
      ...unsendPayload,
      data: { ...unsendPayload.data, guid: "RECOVERED-UNSEND" },
    })
    const read = await makeStoredSemanticCapture({
      ...readPayload,
      data: { ...readPayload.data, guid: "RECOVERED-READ" },
    })
    const delivery = await makeStoredSemanticCapture({
      ...deliveryPayload,
      data: { ...deliveryPayload.data, guid: "RECOVERED-DELIVERY" },
    })
    const nullTextMessage = {
      ...nullTextMessageBase,
      event: { ...nullTextMessageBase.event, text: null, textSha256: null },
    }
    const reaction = {
      ...reactionBase,
      event: {
        ...reactionBase.event,
        actor: { ...reactionBase.event.actor, displayName: null },
        rawTransportValue: null,
      },
    }
    const identifierEdit = {
      ...identifierEditBase,
      event: {
        ...identifierEditBase.event,
        actor: {
          ...identifierEditBase.event.actor,
          externalId: "casey@example.test",
          displayName: "casey@example.test",
        },
        sessionKey: "chat_identifier:casey@example.test",
        chatGuid: null,
        chatIdentifier: "casey@example.test",
        participants: [
          { provider: "imessage-handle" as const, externalId: "casey@example.test", displayName: null },
          { provider: "imessage-handle" as const, externalId: "morgan@example.test", displayName: null },
        ],
      },
    }
    const nullTextEdit = {
      ...nullTextEditBase,
      event: {
        ...nullTextEditBase.event,
        text: null,
        textSha256: null,
        contentSha256: null,
      },
    }
    mocks.listPendingSemanticCaptures.mockReturnValue([
      nullTextMessage,
      reaction,
      observedReaction,
      identifierEdit,
      nullTextEdit,
      unsend,
      read,
      delivery,
    ])
    mocks.repairEvent.mockImplementation(async (event: any) => (
      event.messageGuid === "RECOVERED-OBSERVED-REACTION"
        ? { ...event, shouldNotifyAgent: false }
        : event
    ))
    const bluebubbles = await import("../../../senses/bluebubbles")

    const result = await bluebubbles.recoverCapturedBlueBubblesInboundMessages()

    // A group edit with no chat GUID cannot be routed, exactly like a message in that state.
    expect(result).toEqual({ recovered: 0, skipped: 7, failed: 1 })
    expect(mocks.writeSemanticHandled.mock.calls.map((call: unknown[]) => call[1].outcome).sort()).toEqual([
      "delivery_audit_only",
      "read_audit_only",
      "unsend_capture_only",
      "message_observed",
      "message_observed",
      "message_observed",
      "message_observed",
    ].sort())
    expect(mocks.repairEvent).toHaveBeenCalledWith(expect.objectContaining({
      messageGuid: "RECOVERED-IDENTIFIER-EDIT",
      chat: expect.objectContaining({
        chatGuid: undefined,
        chatIdentifier: "casey@example.test",
        isGroup: true,
        participantHandles: ["casey@example.test", "morgan@example.test"],
      }),
      sender: expect.objectContaining({ displayName: "casey@example.test" }),
      revision: "revision-1",
    }))
    expect(mocks.repairEvent).not.toHaveBeenCalledWith(expect.objectContaining({
      messageGuid: "RECOVERED-NULL-TEXT-EDIT",
    }))
  })

  it("uses safe timestamp fallbacks and treats lookalike timeout errors as ordinary failures", async () => {
    mocks.repairEvent.mockImplementationOnce(async (event: any) => ({
      ...event,
      timestamp: Number.NaN,
    }))
    const bluebubbles = await import("../../../senses/bluebubbles")

    await expect(bluebubbles.handleBlueBubblesEvent(dmTopLevelPayload)).resolves.toEqual(
      expect.objectContaining({ handled: true, notifiedAgent: true }),
    )

    await queueStoredSemanticCapture({
      ...dmTopLevelPayload,
      data: { ...dmTopLevelPayload.data, guid: "LOOKALIKE-TIMEOUT-CAPTURE" },
    })
    const lookalike = new Error("not the canonical timeout message")
    lookalike.name = "BlueBubblesRecoveryTurnTimeoutError"
    mocks.handleInboundTurn.mockRejectedValueOnce(lookalike)

    await expect(bluebubbles.recoverCapturedBlueBubblesInboundMessages()).resolves.toEqual({
      recovered: 0,
      skipped: 1,
      failed: 1,
    })
  })

  it("uses the current instant when a catch-up event has a non-finite timestamp", async () => {
    mocks.listRecentMessages.mockResolvedValueOnce([makeCatchUpMessage({
      messageGuid: "CATCHUP-NON-FINITE-TIMESTAMP",
      timestamp: Number.NaN,
    })])
    const bluebubbles = await import("../../../senses/bluebubbles")

    await expect(bluebubbles.catchUpMissedBlueBubblesMessages({}, {
      upstreamStatus: "error",
      detail: "previous outage",
      lastCheckedAt: new Date().toISOString(),
      pendingRecoveryCount: 0,
    })).resolves.toEqual(expect.objectContaining({
      inspected: 1,
      recovered: 1,
      skipped: 0,
      failed: 0,
      lastRecoveredMessageGuid: "CATCHUP-NON-FINITE-TIMESTAMP",
    }))
  })
})

describe("BlueBubbles reaction capture-only policy", () => {
  beforeEach(() => {
    vi.resetModules()
    resetMocks()
    mocks.getAgentRoot.mockReturnValue(makeTempDir())
  })

  afterEach(() => {
    vi.useRealTimers()
    vi.restoreAllMocks()
    for (const dir of tempDirs.splice(0)) {
      fs.rmSync(dir, { recursive: true, force: true })
    }
  })

  function policyReactionPayload(raw: string, fromMe = false): unknown {
    return {
      ...reactionPayload,
      data: {
        ...reactionPayload.data,
        guid: `POLICY-${raw.replace(/[^a-z0-9]/gi, "-").toUpperCase()}`,
        associatedMessageType: raw,
        handle: { address: "casey@example.test", service: "iMessage" },
        isFromMe: fromMe,
      },
    }
  }

  async function expectCaptureOnly(input: {
    raw: string
    outcome: string
    detailCode?: string | null
    fromMe?: boolean
    expectTrustLookup?: boolean
    payload?: unknown
    expectedActorExternalId?: string
  }): Promise<void> {
    const setIntervalSpy = vi.spyOn(globalThis, "setInterval")
    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.handleBlueBubblesEvent(
      input.payload ?? policyReactionPayload(input.raw, input.fromMe),
      {},
    )

    expect(result).toEqual(expect.objectContaining({
      handled: true,
      notifiedAgent: false,
      kind: "mutation",
    }))
    expect(mocks.writeSemanticHandled).toHaveBeenCalledTimes(1)
    expect(mocks.writeSemanticHandled).toHaveBeenCalledWith(
      "testagent",
      expect.objectContaining({
        outcome: input.outcome,
        detailCode: input.detailCode ?? null,
      }),
    )
    expect(mocks.handleInboundTurn).not.toHaveBeenCalled()
    expect(mocks.runAgent).not.toHaveBeenCalled()
    expect(mocks.sessionPath).not.toHaveBeenCalled()
    expect(mocks.buildSystem).not.toHaveBeenCalled()
    expect(mocks.sendText).not.toHaveBeenCalled()
    expect(mocks.setTyping).not.toHaveBeenCalled()
    expect(mocks.markChatRead).not.toHaveBeenCalled()
    expect(mocks.resolveContext).not.toHaveBeenCalled()
    expect(mocks.getPendingDir).not.toHaveBeenCalled()
    expect(mocks.drainPending).not.toHaveBeenCalled()
    expect(mocks.drainDeferredReturns).not.toHaveBeenCalled()
    expect(mocks.postTurnTrim).not.toHaveBeenCalled()
    expect(mocks.deferPostTurnPersist).not.toHaveBeenCalled()
    expect(mocks.accumulateFriendTokens).not.toHaveBeenCalled()
    expect(setIntervalSpy).not.toHaveBeenCalled()

    const runtimeEvents = new Set([
      "senses.bluebubbles_turn_start",
      "senses.bluebubbles_stream_start",
      "senses.bluebubbles_tool_start",
      "senses.bluebubbles_tool_end",
      "senses.bluebubbles_turn_timeout",
      "senses.bluebubbles_turn_end",
      "senses.bluebubbles_turn_error",
      "senses.bluebubbles_activity_error",
      "bluebubbles.duplicate_outward_suppressed",
    ])
    expect(mocks.emitNervesEvent.mock.calls.some(
      ([event]) => runtimeEvents.has(event.event),
    )).toBe(false)

    const { snapshotBlueBubblesActiveTurns } = await import("../../../senses/bluebubbles/active-turns")
    expect(snapshotBlueBubblesActiveTurns("testagent", 1)).toEqual({
      activeTurnCount: 0,
      stalledTurnCount: 0,
      admissionStalledTurnCount: 0,
      oldestActiveTurnStartedAt: undefined,
      oldestActiveTurnAgeMs: undefined,
    })
    if (input.expectTrustLookup) {
      expect(mocks.findByExternalId).toHaveBeenCalledTimes(1)
      expect(mocks.findByExternalId).toHaveBeenCalledWith(
        "imessage-handle",
        input.expectedActorExternalId ?? "casey@example.test",
      )
    } else {
      expect(mocks.findByExternalId).not.toHaveBeenCalled()
    }
  }

  it.each([
    ["2002", "feedback"],
    ["-love", "removal"],
    ["love", "positive"],
    ["custom", "custom"],
    ["sticker", "unknown"],
  ])("gives self-authorship precedence over the %s %s route", async (raw) => {
    await expectCaptureOnly({
      raw,
      fromMe: true,
      outcome: "ignored_self",
    })
  })

  async function expectReactionTurn(raw: string, payload?: unknown): Promise<string> {
    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.handleBlueBubblesEvent(payload ?? policyReactionPayload(raw), {})

    expect(result).toEqual(expect.objectContaining({ handled: true, notifiedAgent: true }))
    expect(mocks.handleInboundTurn).toHaveBeenCalledTimes(1)
    expect(mocks.runAgent).toHaveBeenCalledTimes(1)
    expect(firstRunAgentOptions()).toEqual(expect.objectContaining({ isReactionSignal: true }))
    return JSON.stringify(firstRunAgentMessages())
  }

  it.each([
    "-love", "3000",
    "-like", "3001",
    "-dislike", "3002",
    "-laugh", "3003",
    "-emphasize", "3004",
    "-question", "3005",
    "-custom", "3006",
  ])("lets the agent see removal alias %s and decide whether to answer", async (raw) => {
    expect(await expectReactionTurn(raw)).toContain("removed their")
  })

  it.each([
    ["love", "loved"], ["2000", "loved"],
    ["like", "liked"], ["2001", "liked"],
    ["dislike", "disliked"], ["2002", "disliked"],
    ["laugh", "laughed at"], ["2003", "laughed at"],
    ["emphasize", "emphasized"], ["2004", "emphasized"],
    ["question", "questioned"], ["2005", "questioned"],
    ["custom", "reacted with custom emoji to"], ["2006", "reacted with custom emoji to"],
  ])("lets the agent see reaction alias %s as %s", async (raw, verb) => {
    expect(await expectReactionTurn(raw)).toContain(verb)
  })

  it.each(["sticker", "4000"])("lets the agent see unknown alias %s by its raw label", async (raw) => {
    expect(await expectReactionTurn(raw)).toContain(`reacted with ${raw}`)
  })

  it("lets the agent see a group reaction as a turn in that group", async () => {
    const payload = policyReactionPayload("question") as typeof reactionPayload
    const groupPayload = {
      ...payload,
      data: {
        ...payload.data,
        guid: "POLICY-GROUP-REACTION",
        chats: [{
          guid: "any;+;synthetic-policy-group",
          style: 43,
          chatIdentifier: "synthetic-policy-group",
          displayName: "Synthetic Group",
          participants: [{ address: "casey@example.test" }, { address: "other@example.test" }],
        }],
      },
    }
    expect(await expectReactionTurn("question", groupPayload)).toContain("questioned")
  })
})

describe("isAgentSelfHandle", () => {
  it("matches a phone number across +/space/paren formatting differences", async () => {
    const bb = await import("../../../senses/bluebubbles")
    expect(bb.isAgentSelfHandle("+1 (415) 555-0000", ["+14155550000"])).toBe(true)
    expect(bb.isAgentSelfHandle("4155550000", ["+14155550000"])).toBe(false) // missing country code = different number
    expect(bb.isAgentSelfHandle("+1-415-555-0000", ["14155550000"])).toBe(true)
  })

  it("matches an email handle case-insensitively", async () => {
    const bb = await import("../../../senses/bluebubbles")
    expect(bb.isAgentSelfHandle("Slugger@Ouro.Bot", ["slugger@ouro.bot"])).toBe(true)
    expect(bb.isAgentSelfHandle("notmine@ouro.bot", ["slugger@ouro.bot"])).toBe(false)
  })

  it("returns false for empty/missing inputs", async () => {
    const bb = await import("../../../senses/bluebubbles")
    expect(bb.isAgentSelfHandle("", ["+14155550000"])).toBe(false)
    expect(bb.isAgentSelfHandle("   ", ["+14155550000"])).toBe(false)
    expect(bb.isAgentSelfHandle(undefined, ["+14155550000"])).toBe(false)
    expect(bb.isAgentSelfHandle("+14155550000", [])).toBe(false)
  })

  it("returns false when the digit-extracted form of one side is empty/short and the raw forms differ", async () => {
    const bb = await import("../../../senses/bluebubbles")
    // Mismatched short numeric forms shouldn't match.
    expect(bb.isAgentSelfHandle("+1", ["+2"])).toBe(false)
  })

  it("treats whitespace-only entries in ownHandles as no-ops (defensive)", async () => {
    const bb = await import("../../../senses/bluebubbles")
    // getBlueBubblesConfig normally filters these out, but the helper itself
    // is robust to them.
    expect(bb.isAgentSelfHandle("slugger@ouro.bot", ["   ", "slugger@ouro.bot"])).toBe(true)
    expect(bb.isAgentSelfHandle("slugger@ouro.bot", ["   "])).toBe(false)
  })

  describe("recordDiscoveredOwnHandle", () => {
    it("captures a new handle and reports newly-added; second call with same normalized form is a no-op", async () => {
      const bb = await import("../../../senses/bluebubbles")
      bb.clearDiscoveredOwnHandles()
      expect(bb.recordDiscoveredOwnHandle("+1 (415) 555-0000")).toBe(true)
      expect(bb.getDiscoveredOwnHandles()).toEqual(["+1 (415) 555-0000"])
      expect(bb.recordDiscoveredOwnHandle("+14155550000")).toBe(false)
      expect(bb.recordDiscoveredOwnHandle("Slugger@Ouro.Bot")).toBe(true)
      expect(bb.getDiscoveredOwnHandles()).toEqual(["+1 (415) 555-0000", "Slugger@Ouro.Bot"])
    })

    it("rejects empty/whitespace inputs", async () => {
      const bb = await import("../../../senses/bluebubbles")
      bb.clearDiscoveredOwnHandles()
      expect(bb.recordDiscoveredOwnHandle("")).toBe(false)
      expect(bb.recordDiscoveredOwnHandle("   ")).toBe(false)
      expect(bb.recordDiscoveredOwnHandle(undefined)).toBe(false)
      expect(bb.getDiscoveredOwnHandles()).toEqual([])
    })

    it("isAgentSelfHandle uses discovered handles after recording — proves the auto-detection unblocks subsequent group echoes", async () => {
      const bb = await import("../../../senses/bluebubbles")
      bb.clearDiscoveredOwnHandles()
      bb.recordDiscoveredOwnHandle("+1 (415) 555-1111")
      const discovered = bb.getDiscoveredOwnHandles()
      expect(bb.isAgentSelfHandle("+14155551111", discovered)).toBe(true)
    })
  })

  it("falls through to substring/case match for non-phone non-email handles", async () => {
    const bb = await import("../../../senses/bluebubbles")
    expect(bb.isAgentSelfHandle("UID-ABC123", ["uid-abc123"])).toBe(true)
  })
})

describe("BlueBubbles failed reply retry", () => {
  // Real failures from 2026-10-27 in chat:any;-;owner@example.test: both replies
  // timed out at the final transport and were wrongly marked handled.
  const stuckGuid = "F53240B5-491C-4BA1-8707-4DC8E4D00727"
  const retriedGuid = "E7080C7C-81EE-4C97-8369-6695349CDD12"
  const otherChatGuid = "6C4F1D2E-8A1B-4F3C-9D5E-2B7A0C9E1F34"
  const recoveryBackoffMs = 11 * 60_000

  function dmPayload(guid: string, handle = "owner@example.test") {
    return {
      ...dmTopLevelPayload,
      data: {
        ...dmTopLevelPayload.data,
        guid,
        handle: { address: handle, service: "iMessage" },
        chats: [{ guid: `any;-;${handle}`, style: 45, chatIdentifier: handle, displayName: "" }],
      },
    }
  }

  async function sendTimeout(): Promise<never> {
    const { BlueBubblesSendError } = await import("../../../senses/bluebubbles/client")
    throw new BlueBubblesSendError({
      message: "BlueBubbles send failed (timeout): The operation was aborted due to timeout",
      httpStatus: null,
      errorCode: "timeout",
      transportInvoked: true,
    })
  }

  function handledFor(capture: { keyHash: string }): any {
    return mocks.semanticHandled.get(capture.keyHash)
  }

  function acceptedSends(): number {
    return mocks.sendText.mock.settledResults.filter((result) => result.type === "fulfilled").length
  }

  beforeEach(() => {
    vi.resetModules()
    resetMocks()
    vi.useFakeTimers({ toFake: ["Date"] })
    vi.setSystemTime(new Date("2026-10-27T17:56:00.000Z"))
  })

  afterEach(() => {
    vi.useRealTimers()
    vi.restoreAllMocks()
    for (const dir of tempDirs.splice(0)) {
      fs.rmSync(dir, { recursive: true, force: true })
    }
  })

  it("keeps the capture pending without a terminal receipt after the reply send times out", async () => {
    const payload = dmPayload(stuckGuid)
    const capture = await makeStoredSemanticCapture(payload)
    mocks.sendText.mockImplementationOnce(sendTimeout)

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.handleBlueBubblesEvent(payload)

    expect(result).toEqual(expect.objectContaining({ notifiedAgent: false, reason: "delivery_failed" }))
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_final_transport_failed",
      meta: expect.objectContaining({
        messageGuid: stuckGuid,
        reason: "BlueBubbles send failed (timeout): The operation was aborted due to timeout",
      }),
    }))
    expect(handledFor(capture)).toBeUndefined()
    expect(mocks.listPendingSemanticCaptures().map((pending: any) => pending.keyHash)).toContain(capture.keyHash)
    expect(mocks.postTurnPersist).not.toHaveBeenCalled()
  })

  it("delivers the reply once on a later recovery pass and only then publishes the terminal receipt", async () => {
    const payload = dmPayload(retriedGuid)
    const capture = await makeStoredSemanticCapture(payload)
    mocks.sendText.mockImplementationOnce(sendTimeout)

    const bluebubbles = await import("../../../senses/bluebubbles")
    await expect(bluebubbles.handleBlueBubblesEvent(payload)).resolves.toEqual(
      expect.objectContaining({ reason: "delivery_failed" }),
    )
    expect(handledFor(capture)).toBeUndefined()

    // A timed-out send may still land, so an immediate recovery pass waits.
    await bluebubbles.recoverCapturedBlueBubblesInboundMessages()
    expect(mocks.sendText).toHaveBeenCalledTimes(1)
    expect(mocks.runAgent).toHaveBeenCalledTimes(1)

    vi.setSystemTime(Date.now() + recoveryBackoffMs)
    const recovery = await bluebubbles.recoverCapturedBlueBubblesInboundMessages()

    expect(recovery).toEqual(expect.objectContaining({ recovered: 1, failed: 0 }))
    expect(mocks.sendText).toHaveBeenCalledTimes(2)
    expect(mocks.sendText.mock.calls[1]?.[0]).toEqual(expect.objectContaining({ text: "got it" }))
    expect(acceptedSends()).toBe(1)
    // The failed reply never reached session history, so exactly one reply is projected.
    expect(mocks.postTurnPersist).toHaveBeenCalledTimes(1)
    expect(handledFor(capture)).toEqual(expect.objectContaining({ outcome: "message_completed" }))

    vi.setSystemTime(Date.now() + recoveryBackoffMs)
    await bluebubbles.recoverCapturedBlueBubblesInboundMessages()
    expect(mocks.sendText).toHaveBeenCalledTimes(2)
  })

  it("gives up with a terminal receipt and an error after three failed reply sends", async () => {
    const payload = dmPayload(stuckGuid)
    const capture = await makeStoredSemanticCapture(payload)
    mocks.sendText.mockImplementation(sendTimeout)

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(payload)
    vi.setSystemTime(Date.now() + recoveryBackoffMs)
    await bluebubbles.recoverCapturedBlueBubblesInboundMessages()
    expect(handledFor(capture)).toBeUndefined()

    vi.setSystemTime(Date.now() + recoveryBackoffMs)
    await bluebubbles.recoverCapturedBlueBubblesInboundMessages()

    expect(mocks.sendText).toHaveBeenCalledTimes(3)
    expect(handledFor(capture)).toEqual(expect.objectContaining({
      outcome: "message_observed",
      detailCode: "reply_delivery_retries_exhausted",
    }))
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      level: "error",
      event: "senses.bluebubbles_reply_delivery_abandoned",
      meta: expect.objectContaining({ messageGuid: stuckGuid, failedAttempts: 3 }),
    }))

    vi.setSystemTime(Date.now() + recoveryBackoffMs)
    await bluebubbles.recoverCapturedBlueBubblesInboundMessages()
    expect(mocks.sendText).toHaveBeenCalledTimes(3)
  })

  it("does not send again when a crash left a reply that already used every attempt", async () => {
    const agentRoot = makeTempDir()
    mocks.getAgentRoot.mockReturnValue(agentRoot)
    const payload = dmPayload(stuckGuid)
    const capture = await makeStoredSemanticCapture(payload)
    const outbound = await import("../../../senses/bluebubbles/outbound-state")
    const { record } = outbound.reserveBlueBubblesOutbound({
      agentRoot,
      idempotencyKey: `bluebubbles-inbound-reply:${capture.keyHash}`,
      chat: {
        chatGuid: "any;-;owner@example.test",
        chatIdentifier: "owner@example.test",
        isGroup: false,
        sessionKey: "chat:any;-;owner@example.test",
        sendTarget: { kind: "chat_guid", value: "any;-;owner@example.test" },
        participantHandles: [],
      },
      attachment: { serverUrl: "http://bluebubbles.local", accountId: "default" },
      text: "got it",
      tempGuid: "temp-exhausted",
    })
    for (let attempt = 0; attempt < 3; attempt++) {
      outbound.markBlueBubblesOutboundFailed({
        agentRoot,
        recordId: record.recordId,
        failedAt: new Date().toISOString(),
        reason: "BlueBubbles send failed (timeout): The operation was aborted due to timeout",
      })
    }

    const bluebubbles = await import("../../../senses/bluebubbles")
    const result = await bluebubbles.handleBlueBubblesEvent(payload)

    expect(result).toEqual(expect.objectContaining({ reason: "already_processed" }))
    expect(mocks.runAgent).not.toHaveBeenCalled()
    expect(mocks.sendText).not.toHaveBeenCalled()
    expect(handledFor(capture)).toEqual(expect.objectContaining({ outcome: "message_observed", detailCode: null }))
  })

  it("does not reply again when the timed-out reply reached the chat after all", async () => {
    const payload = dmPayload(retriedGuid)
    const capture = await makeStoredSemanticCapture(payload)
    mocks.sendText.mockImplementationOnce(sendTimeout)

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(payload)
    mocks.listRecentMessages.mockResolvedValue([
      {
        kind: "message",
        messageGuid: "late-reply-guid",
        fromMe: true,
        timestamp: Date.now() + 30_000,
        text: "got it",
        chat: { chatGuid: "any;-;owner@example.test" },
      },
    ])

    vi.setSystemTime(Date.now() + recoveryBackoffMs)
    await bluebubbles.recoverCapturedBlueBubblesInboundMessages()

    expect(mocks.listRecentMessages).toHaveBeenCalledWith(expect.objectContaining({ chatGuid: "any;-;owner@example.test" }))
    expect(mocks.sendText).toHaveBeenCalledTimes(1)
    expect(mocks.runAgent).toHaveBeenCalledTimes(1)
    expect(handledFor(capture)).toEqual(expect.objectContaining({
      outcome: "message_completed",
      detailCode: "reply_visible_after_failed_send",
    }))
  })

  it("closes a timed-out reply as soon as it shows up in the chat, without waiting for the retry delay", async () => {
    const payload = dmPayload(retriedGuid)
    const capture = await makeStoredSemanticCapture(payload)
    mocks.sendText.mockImplementationOnce(sendTimeout)

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(payload)
    expect(handledFor(capture)).toBeUndefined()
    mocks.listRecentMessages.mockResolvedValue([
      {
        kind: "message",
        messageGuid: "late-reply-guid",
        fromMe: true,
        timestamp: Date.now() + 30_000,
        text: "got it",
        chat: { chatGuid: "any;-;owner@example.test" },
      },
    ])

    // The next recovery pass, a minute later, finds the reply that arrived.
    vi.setSystemTime(Date.now() + 60_000)
    await bluebubbles.recoverCapturedBlueBubblesInboundMessages()

    expect(mocks.sendText).toHaveBeenCalledTimes(1)
    expect(mocks.runAgent).toHaveBeenCalledTimes(1)
    expect(handledFor(capture)).toEqual(expect.objectContaining({
      outcome: "message_completed",
      detailCode: "reply_visible_after_failed_send",
    }))
  })

  it("keeps waiting on a timed-out reply when the chat cannot be read before the retry delay", async () => {
    const payload = dmPayload(retriedGuid)
    const capture = await makeStoredSemanticCapture(payload)
    mocks.sendText.mockImplementationOnce(sendTimeout)

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(payload)
    mocks.listRecentMessages.mockRejectedValue(new TypeError("fetch failed"))

    vi.setSystemTime(Date.now() + 60_000)
    await bluebubbles.recoverCapturedBlueBubblesInboundMessages()

    expect(mocks.sendText).toHaveBeenCalledTimes(1)
    expect(mocks.runAgent).toHaveBeenCalledTimes(1)
    expect(handledFor(capture)).toBeUndefined()
  })

  it("still retries when the only later agent message answered something else", async () => {
    const payload = dmPayload(retriedGuid)
    const capture = await makeStoredSemanticCapture(payload)
    mocks.sendText.mockImplementationOnce(sendTimeout)

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(payload)
    mocks.listRecentMessages.mockResolvedValue([
      { kind: "message", fromMe: true, timestamp: Date.now() + 30_000, text: "yes, I'm here", chat: { chatGuid: "any;-;owner@example.test" } },
      { kind: "message", fromMe: true, timestamp: Date.now() + 30_000, text: "got it", chat: { chatGuid: "any;-;someone-else" } },
      { kind: "message", fromMe: true, timestamp: Date.now() - 60_000, text: "got it", chat: { chatGuid: "any;-;owner@example.test" } },
      { kind: "message", fromMe: false, timestamp: Date.now() + 30_000, text: "got it", chat: { chatGuid: "any;-;owner@example.test" } },
    ])

    vi.setSystemTime(Date.now() + recoveryBackoffMs)
    await bluebubbles.recoverCapturedBlueBubblesInboundMessages()

    expect(mocks.sendText).toHaveBeenCalledTimes(2)
    expect(handledFor(capture)).toEqual(expect.objectContaining({ outcome: "message_completed", detailCode: null }))
  })

  it("defers the retry without counting a failure when the chat history cannot be read", async () => {
    const payload = dmPayload(retriedGuid)
    const capture = await makeStoredSemanticCapture(payload)
    mocks.sendText.mockImplementationOnce(sendTimeout)

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(payload)
    mocks.listRecentMessages.mockRejectedValueOnce(new Error("BlueBubbles unreachable"))

    vi.setSystemTime(Date.now() + recoveryBackoffMs)
    const deferred = await bluebubbles.recoverCapturedBlueBubblesInboundMessages()

    expect(deferred).toEqual(expect.objectContaining({ recovered: 0, failed: 0 }))
    expect(mocks.sendText).toHaveBeenCalledTimes(1)
    expect(handledFor(capture)).toBeUndefined()
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_reply_retry_deferred",
      meta: expect.objectContaining({ reason: "BlueBubbles unreachable" }),
    }))

    mocks.listRecentMessages.mockRejectedValueOnce("history string failure")
    await bluebubbles.recoverCapturedBlueBubblesInboundMessages()
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.bluebubbles_reply_retry_deferred",
      meta: expect.objectContaining({ reason: "history string failure" }),
    }))
    expect(mocks.sendText).toHaveBeenCalledTimes(1)

    await bluebubbles.recoverCapturedBlueBubblesInboundMessages()
    expect(mocks.sendText).toHaveBeenCalledTimes(2)
    expect(handledFor(capture)).toEqual(expect.objectContaining({ outcome: "message_completed" }))
  })

  it("retries a reply that failed before attempts were counted, and without a chat history reader", async () => {
    const agentRoot = mocks.getAgentRoot()
    const payload = dmPayload(retriedGuid)
    const capture = await queueStoredSemanticCapture(payload)
    const outbound = await import("../../../senses/bluebubbles/outbound-state")
    const { record } = outbound.reserveBlueBubblesOutbound({
      agentRoot,
      idempotencyKey: `bluebubbles-inbound-reply:${capture.keyHash}`,
      chat: {
        chatGuid: "any;-;owner@example.test",
        chatIdentifier: "owner@example.test",
        isGroup: false,
        sessionKey: "chat:any;-;owner@example.test",
        sendTarget: { kind: "chat_guid", value: "any;-;owner@example.test" },
        participantHandles: [],
      },
      attachment: { serverUrl: "http://bluebubbles.local", accountId: "default" },
      text: "got it",
      tempGuid: "temp-legacy",
      now: "2026-10-27T17:00:00.000Z",
    })
    fs.writeFileSync(
      outbound.blueBubblesOutboundRecordPath(agentRoot, record.recordId),
      JSON.stringify({ ...record, status: "failed", updatedAt: "2026-10-27T17:00:00.000Z" }),
    )
    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient({} as any, {} as any)

    const bluebubbles = await import("../../../senses/bluebubbles")
    const recovery = await bluebubbles.recoverCapturedBlueBubblesInboundMessages({
      createClient: () => ({ ...client, listRecentMessages: undefined }) as any,
    })

    expect(recovery).toEqual(expect.objectContaining({ recovered: 1 }))
    expect(mocks.sendText).toHaveBeenCalledTimes(1)
    expect(handledFor(capture)).toEqual(expect.objectContaining({ outcome: "message_completed" }))
  })

  it("gives a terminal receipt when mid-turn speech was visible and the final send never reached the transport", async () => {
    const payload = dmPayload(stuckGuid)
    const capture = await makeStoredSemanticCapture(payload)
    mocks.runAgent.mockImplementationOnce(async (_messages: any, callbacks: any) => {
      callbacks.onModelStart()
      callbacks.onTextChunk("checking on that now")
      await callbacks.flushNow()
      callbacks.onTextChunk("got it")
      return {
        outcome: "settled",
        completion: { answer: "got it", intent: "complete" },
        usage: { input_tokens: 10, output_tokens: 5, reasoning_tokens: 0, total_tokens: 15 },
      }
    })
    mocks.sendTextBeforeTransport
      .mockImplementationOnce(() => undefined)
      .mockImplementationOnce(() => Promise.reject(new Error("chat_unresolved")))

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(payload)

    expect(handledFor(capture)).toEqual(expect.objectContaining({ outcome: "message_observed" }))
  })

  it("counts a retry that fails before reaching the transport toward the cap", async () => {
    const payload = dmPayload(stuckGuid)
    const capture = await makeStoredSemanticCapture(payload)
    mocks.sendText.mockImplementation(sendTimeout)
    mocks.sendTextBeforeTransport.mockImplementation(() => Promise.reject(new Error("chat_unresolved")))
    mocks.sendTextBeforeTransport.mockImplementationOnce(() => undefined)

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(payload)
    for (let pass = 0; pass < 2; pass++) {
      vi.setSystemTime(Date.now() + recoveryBackoffMs)
      await bluebubbles.recoverCapturedBlueBubblesInboundMessages()
    }

    expect(mocks.sendText).toHaveBeenCalledTimes(1)
    expect(mocks.runAgent).toHaveBeenCalledTimes(3)
    expect(handledFor(capture)).toEqual(expect.objectContaining({
      detailCode: "reply_delivery_retries_exhausted",
    }))
  })

  it("does not retry a turn whose mid-turn speech already reached the friend", async () => {
    const payload = dmPayload(stuckGuid)
    const capture = await makeStoredSemanticCapture(payload)
    mocks.runAgent.mockImplementationOnce(async (_messages: any, callbacks: any) => {
      callbacks.onModelStart()
      callbacks.onTextChunk("checking on that now")
      await callbacks.flushNow()
      callbacks.onTextChunk("got it")
      return {
        outcome: "settled",
        completion: { answer: "got it", intent: "complete" },
        usage: { input_tokens: 10, output_tokens: 5, reasoning_tokens: 0, total_tokens: 15 },
      }
    })
    mocks.sendText.mockResolvedValueOnce({ messageGuid: "speech-guid" }).mockImplementationOnce(sendTimeout)

    const bluebubbles = await import("../../../senses/bluebubbles")
    await expect(bluebubbles.handleBlueBubblesEvent(payload)).resolves.toEqual(
      expect.objectContaining({ reason: "delivery_failed" }),
    )

    expect(handledFor(capture)).toEqual(expect.objectContaining({ outcome: "message_observed" }))
    const outbound = await import("../../../senses/bluebubbles/outbound-state")
    expect(outbound.readBlueBubblesOutboundRecordByIdempotencyKey(
      mocks.getAgentRoot(),
      `bluebubbles-inbound-reply:${capture.keyHash}`,
    )).toEqual(expect.objectContaining({ status: "pending-manual-verification" }))
  })

  it("still recovers a different message while one message keeps failing", async () => {
    const stuckPayload = dmPayload(stuckGuid)
    const stuckCapture = await makeStoredSemanticCapture(stuckPayload)
    mocks.sendText.mockImplementation(async (input: any) => {
      if (input.chat.chatGuid === "any;-;owner@example.test") return sendTimeout()
      return { messageGuid: "sent-guid" }
    })

    const bluebubbles = await import("../../../senses/bluebubbles")
    await bluebubbles.handleBlueBubblesEvent(stuckPayload)
    const otherCapture = await queueStoredSemanticCapture(dmPayload(otherChatGuid, "friend@example.com"))

    vi.setSystemTime(Date.now() + recoveryBackoffMs)
    const recovery = await bluebubbles.recoverCapturedBlueBubblesInboundMessages()

    expect(recovery).toEqual(expect.objectContaining({ recovered: 1 }))
    expect(handledFor(otherCapture)).toEqual(expect.objectContaining({ outcome: "message_completed" }))
    expect(handledFor(stuckCapture)).toBeUndefined()
    expect(mocks.listPendingSemanticCaptures().map((pending: any) => pending.keyHash)).toContain(stuckCapture.keyHash)
  })
})
