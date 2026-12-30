import { AsyncLocalStorage } from "node:async_hooks"
import { createHash, createHmac } from "node:crypto"
import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"

import { afterAll, afterEach, beforeAll, describe, expect, it, vi } from "vitest"
import { FileFriendStore, getChannelCapabilities } from "@ouro.bot/friends"
import Database from "better-sqlite3"

import { canonicalApprovalArguments, openApprovalStore, type ApprovalOwnerBinding, type ApprovalRecord } from "../../heart/approval-store"
import type { ApprovalProposalRequest, runAgent } from "../../heart/core"
import { isExactRawSessionRedactionMarker, loadSessionEnvelopeFile, projectProviderMessages, selectEffectiveSessionEvents } from "../../heart/session-events"
import { readSessionTransaction, withSessionTurnLease } from "../../mind/session-transaction"
import { createLogger, type DurableLogSink, type LogEvent } from "../../nerves"
import { setRuntimeLogger } from "../../nerves/runtime"
import { digestJson, validateAdvertisedToolArguments } from "../../repertoire/tool-arguments"
import { execTool, resolveToolDefinition } from "../../repertoire/tools"
import { createProductionTelegramRelationshipComposition, createTelegramSenseApp, opaqueTelegramSubject, readOrCreateTelegramIdentityKey } from "../../senses/telegram"
import { telegramApprovalEvidenceMac } from "../../senses/telegram-evidence"
import { createTelegramApprovalRuntime as createNativeTelegramApprovalRuntime } from "../../senses/telegram-approval-runtime"
import { approvalRelayToken } from "../../a2a/approval-relay"
import { FileApprovalCheckpointStore, FileApprovalTokenStore } from "../../heart/approval-files"
import { digestApprovalToolDefinition } from "../../heart/tool-approval"
import { createMinimaxProviderRuntime } from "../../heart/providers/minimax"
import { TelegramApiError, type TelegramBotApi, type TelegramUpdate } from "../../senses/telegram-client"
import { createTelegramApprovalEffectPort, createTelegramAuthorizedEffectExecutor, FileTelegramEffectJournal, recordTelegramEffectsInSession, type TelegramApprovalEffectPort } from "../../senses/telegram-effect-adapter"
import { getSenseSessionPath } from "../../senses/shared-turn"
import { loadSampleProductNow, ownerRestartTool, ownerRestartTools, sampleOwnerSession, useSampleProduct, type SampleHouse } from "../test-helpers/sample-product"
import type { ToolContext, ToolDefinition } from "../../repertoire/tools-base"
import { a003RetainedHistoryEnvelope } from "../fixtures/a003-session"
import { createPhaseTimer } from "../test-helpers/phase-timer"

// Hardware fsync barriers and OS boot/process probes are tested in atomic-file, session-transaction,
// habit-lifecycle, telegram-effect-adapter, and nerves durability suites. This lifecycle
// suite writes ephemeral per-test temp dirs that are removed in afterEach; skipping hardware flushes
// and memoizing this worker's immutable boot/process identity preserves real file writes, atomic
// renames, permissions, and SQLite transactions while eliminating ~50-100 fsyncs per test.
vi.mock("node:fs", async (importOriginal) => {
  const actual = await importOriginal<typeof import("node:fs")>()
  const fsyncSync = () => undefined
  return { ...actual, fsyncSync, default: { ...actual, fsyncSync } }
})
vi.mock("fs", async (importOriginal) => {
  const actual = await importOriginal<typeof import("node:fs")>()
  const fsyncSync = () => undefined
  return { ...actual, fsyncSync, default: { ...actual, fsyncSync } }
})
vi.mock("../../heart/sqlite", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../heart/sqlite")>()
  return {
    ...actual,
    openDatabase: (filename: string, options?: Parameters<typeof actual.openDatabase>[1]) => {
      const database = actual.openDatabase(filename, options)
      if (!options?.readonly) {
        database.pragma("synchronous = OFF")
        if (filename.endsWith(".turn.lock")) database.pragma("journal_mode = MEMORY")
      }
      return database
    },
  }
})
vi.mock("../../heart/habits/habit-lifecycle", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../heart/habits/habit-lifecycle")>()
  let cachedBootIdentity: string | undefined
  let cachedSelfStartedAt: string | null | undefined
  return {
    ...actual,
    probeHabitBootIdentity: (deps?: Parameters<typeof actual.probeHabitBootIdentity>[0]) => {
      if (deps && Object.keys(deps).length > 0) return actual.probeHabitBootIdentity(deps)
      cachedBootIdentity ??= actual.probeHabitBootIdentity()
      return cachedBootIdentity
    },
    probeHabitProcessStartedAt: (pid: number, deps?: Parameters<typeof actual.probeHabitProcessStartedAt>[1]) => {
      if (pid !== process.pid || (deps && Object.keys(deps).length > 0)) return actual.probeHabitProcessStartedAt(pid, deps)
      if (cachedSelfStartedAt === undefined) cachedSelfStartedAt = actual.probeHabitProcessStartedAt(pid)
      return cachedSelfStartedAt
    },
  }
})

const scenarioHandleDigest = "a".repeat(64)
const roots: string[] = []
const effectStores: FileTelegramEffectJournal[] = []
const fixtureCredentials = { botToken: "777:fixture", botId: "777", authorizedUserId: "42", authorizedChatId: "42" } as const
let ownerTemplate: {
  root: string
  identityKey: string
  subject: string
  sessionKey: string
  ingress: { eventId: string; reference: string }
  baseSessionRevision: string
} | null = null

function createInMemoryDurableSink(events?: LogEvent[]): DurableLogSink {
  const sink = ((entry: LogEvent): void => { events?.push(entry) }) as DurableLogSink
  sink.barrier = () => Promise.resolve()
  return sink
}

async function ensureOwnerTemplate() {
  if (ownerTemplate) return ownerTemplate
  const templateRoot = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-approval-template-"))
  try {
    const friends = new FileFriendStore(path.join(templateRoot, "friends"))
    const now = new Date().toISOString()
    await friends.put("friend-ari", {
      id: "friend-ari", name: "Ari", trustLevel: "family", admissionState: "active", initiativePolicy: "proactive", capabilityProfileId: "sample-owner",
      externalIds: [{ provider: "telegram-user", externalId: "42", tenantId: "777", linkedAt: now }], tenantMemberships: [], toolPreferences: {}, notes: {}, totalTokens: 0, createdAt: now, updatedAt: now, schemaVersion: 1,
    })
    fs.writeFileSync(path.join(templateRoot, "tool-profiles.json"), JSON.stringify({ version: 2, profiles: {
      "sample-owner": { version: 3, contextScopes: ["household.private"], toolNames: ["house_restart", "house_chore"], effectScopes: ["telegram.owner_event", "telegram.proactive"] },
      "sample-household": { version: 1, contextScopes: ["own_requests"], toolNames: ["house_restart"], effectScopes: ["telegram.request_return"] },
    } }))
    await createProductionTelegramRelationshipComposition("caretaker", fixtureCredentials, templateRoot)
    const identityKey = readOrCreateTelegramIdentityKey(templateRoot)
    const subject = opaqueTelegramSubject(identityKey, "777", "42", "42")
    const sessionKey = `telegram:${subject}`
    const sessionPath = getSenseSessionPath("caretaker", "friend-ari", "telegram", sessionKey, templateRoot)
    const effects = new FileTelegramEffectJournal(path.join(templateRoot, "state", "telegram", "ingress"))
    let ingress: { eventId: string; reference: string }
    try {
      ingress = await recordTelegramEffectsInSession({
        store: effects, sessionPath, artifacts: [], inbound: { text: "restart calibre-web", reference: "telegram-inbound:owner-request" },
      })
    } finally {
      effects.close()
    }
    const baseSessionRevision = await withSessionTurnLease(sessionPath, async (lease) => readSessionTransaction(sessionPath, lease).revision)
    // Keep only the durable owner/session files in the template so every test gets its own fresh turn lock and ingress dir.
    for (const suffix of [".turn.lock", ".turn.lock-journal", ".turn.lock-wal", ".turn.lock-shm"]) {
      fs.rmSync(`${sessionPath}${suffix}`, { force: true })
    }
    fs.rmSync(path.join(templateRoot, "state", "telegram", "ingress"), { recursive: true, force: true })
    ownerTemplate = { root: templateRoot, identityKey, subject, sessionKey, ingress, baseSessionRevision }
    return ownerTemplate
  } catch (error) {
    fs.rmSync(templateRoot, { recursive: true, force: true })
    throw error
  }
}

/** A protected tool that binds nothing to the owner's own request. */
const resumeDownloads = vi.fn(async () => ({ ok: true }))
const resumeDownloadsTool: ToolDefinition = {
  tool: { type: "function", function: { name: "house_resume_downloads", description: "Resume the house's downloads.", parameters: { type: "object", properties: {}, additionalProperties: false } } },
  ax: { ...ownerRestartTool.ax!, id: "tool:house_resume_downloads", confirm: "Resume the house's downloads?" },
  approvalPolicy: () => ({ kind: "required", policyId: "sample.resume.v1", actionClass: "sample_resume", requiresSoleCall: true }),
  riskProfile: { mutates: "external_side_effect", risk: "high", reason: "resumes the house's downloads" },
  handler: async () => JSON.stringify(await resumeDownloads()),
}

/** The approval the product's acceptance run is running a call for. */
const approvedCall = new AsyncLocalStorage<{ approvalId: string; argumentDigest: string }>()

function createTelegramApprovalRuntime(options: Parameters<typeof createNativeTelegramApprovalRuntime>[0]) {
  const agentRoot = options.dependencies?.agentRoot
  if (!agentRoot) throw new Error("production lifecycle fixture requires its own root")
  return createNativeTelegramApprovalRuntime({
    ...options,
    dependencies: {
      getProviderRuntime: async () => createMinimaxProviderRuntime("MiniMax-M3", { apiKey: "isolated-fixture" }),
      getSharedMcpManager: async () => null,
      ...options.dependencies,
    },
  })
}

function root(): string {
  const value = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-approval-production-"))
  roots.push(value)
  return value
}

function proposalRequest(liveToolContext: ToolContext, name = "house_restart", args: Record<string, string> = { container: "calibre-web" }): ApprovalProposalRequest {
  const definition = resolveToolDefinition(name)!
  const validated = validateAdvertisedToolArguments(JSON.stringify(args), definition.tool.function.parameters!)
  if (!validated.ok) throw new Error(validated.reason)
  const policy = definition.approvalPolicy!(args)
  if (policy.kind !== "required") throw new Error("restart policy is not protected")
  return {
    toolCall: { id: "call-restart", type: "function", function: { name, arguments: JSON.stringify(args) } },
    arguments: args,
    schemaDigest: validated.value.schemaDigest,
    toolDigest: digestApprovalToolDefinition(definition, validated.value.schemaDigest, policy.policyId),
    policyDigest: digestJson({ policyId: policy.policyId, actionClass: policy.actionClass, classification: "required" }),
    policyId: policy.policyId,
    actionClass: policy.actionClass,
    frozenAssistantMessage: { role: "assistant", content: null, tool_calls: [{ id: "call-restart", type: "function", function: { name, arguments: JSON.stringify(args) } }] },
    preCallMessages: projectProviderMessages(loadSessionEnvelopeFile(liveToolContext.currentSession!.sessionPath!)!),
    liveToolContext,
  }
}

function callback(data: string, queryId = "query-1"): TelegramUpdate {
  return { update_id: 1, callback_query: { id: queryId, from: { id: 42 }, data, message: { message_id: 101, chat: { id: 42 } } } }
}

async function ownerFixture(agentRoot: string, restartContainer: () => Promise<unknown>) {
  const template = await ensureOwnerTemplate()
  fs.cpSync(template.root, agentRoot, { recursive: true })
  fs.chmodSync(path.join(agentRoot, "state", "senses", "telegram"), 0o700)
  fs.chmodSync(path.join(agentRoot, "state", "senses", "telegram", "identity.key"), 0o600)
  const credentials = { ...fixtureCredentials }
  const friends = new FileFriendStore(path.join(agentRoot, "friends"))
  const composition = await createProductionTelegramRelationshipComposition("caretaker", credentials, agentRoot)
  const { identityKey, subject, sessionKey, ingress, baseSessionRevision } = template
  const sessionPath = getSenseSessionPath("caretaker", "friend-ari", "telegram", sessionKey, agentRoot)
  const binding: ApprovalOwnerBinding = { friendId: "friend-ari", requestId: ingress.reference, sessionEventId: ingress.eventId, sessionKey, profileVersion: 3 }
  const resolveOwnerRelationship = (current: ApprovalOwnerBinding) => composition.resolveRelationshipAuthorization!({
    friendId: current.friendId, requestId: current.requestId, sessionEventId: current.sessionEventId, sessionKey: current.sessionKey,
    botId: "777", userId: "42", chatId: "42",
  })
  const runtimeContext: ToolContext & { house: SampleHouse } = {
    signin: async () => undefined,
    agentName: "caretaker", agentRoot,
    house: {
      find: vi.fn(async (name: string) => name === "calibre-web" ? { id: "container-1", name } : null),
      restart: vi.fn(restartContainer),
    },
  }
  const relationship = await resolveOwnerRelationship(binding)
  const requestContext: ToolContext & { house: SampleHouse } = {
    ...runtimeContext,
    currentSession: { friendId: binding.friendId, channel: "telegram", key: sessionKey, sessionPath },
    relationshipAuthorization: {
      ...relationship, requestId: binding.requestId,
      authorizeTool: async (name, args) => (await resolveOwnerRelationship(binding)).authorizeTool(name, args),
    },
  }
  const resolveLiveToolContext = async (record: ApprovalRecord): Promise<ToolContext> => {
    const envelope = loadSessionEnvelopeFile(sessionPath)
    const ingress = envelope && selectEffectiveSessionEvents(envelope.events).findLast((event) => event.role === "user")
    const friend = await friends.get(binding.friendId)
    if (!ingress || !friend) throw new Error("current fixture owner ingress is unavailable")
    const current = await resolveOwnerRelationship({ ...binding, requestId: `approval:${record.approvalId}`, sessionEventId: ingress.id })
    return {
      ...runtimeContext,
      currentSession: { friendId: binding.friendId, channel: "telegram", key: sessionKey, sessionPath },
      context: { friend, channel: getChannelCapabilities("telegram") }, friendStore: friends,
      relationshipAuthorization: current,
    }
  }
  return {
    friends, binding, sessionPath, requestContext, runtimeContext, composition, credentials,
    baseSessionRevision,
    runtimeOptions: { toolContext: runtimeContext, resolveOwnerRelationship, resolveLiveToolContext, subject, identityKey },
  }
}

/** The owner's standing word that this restart needs no approval. */
function standingGrant(agentRoot: string): NonNullable<SampleHouse["standing"]> {
  return {
    kind: "standing", agentRoot, key: "restart:calibre-web", target: "calibre-web",
    expectedPolicyVersion: 1, expectedDesiredStateVersion: 1, expectedGrantVersion: 1, requester: {}, authorizationVersion: 3,
  }
}

function pending(agentRoot: string): Array<Record<string, unknown>> {
  return JSON.parse(fs.readFileSync(path.join(agentRoot, "state", "approvals", "telegram-pending.json"), "utf8")) as Array<Record<string, unknown>>
}

function approvalEffects(agentRoot: string, api: TelegramBotApi, owner: Awaited<ReturnType<typeof ownerFixture>>): TelegramApprovalEffectPort {
  const store = new FileTelegramEffectJournal(path.join(agentRoot, "state", "telegram", "effects"))
  effectStores.push(store)
  const target = { kind: "approved_relationship" as const, friendId: owner.binding.friendId, sessionKey: owner.binding.sessionKey }
  const execute = createTelegramAuthorizedEffectExecutor({
    store,
    api,
    authorize: owner.composition.authorizeRelationshipEffect!,
  })
  return createTelegramApprovalEffectPort({
    target,
    chatId: "42",
    execute,
    record: (artifact) => recordTelegramEffectsInSession({
      store,
      sessionPath: owner.sessionPath,
      artifacts: [artifact],
    }),
  })
}

beforeAll(async () => {
  // The owner composition asks the product for the owner's profile, and the per-test product isn't loaded yet.
  const unload = await loadSampleProductNow()
  try { await ensureOwnerTemplate() } finally { unload() }
})

afterAll(() => {
  if (ownerTemplate) {
    fs.rmSync(ownerTemplate.root, { recursive: true, force: true })
    ownerTemplate = null
  }
})

afterEach(() => {
  setRuntimeLogger(null)
  for (const store of effectStores.splice(0)) store.close()
  for (const directory of roots.splice(0)) fs.rmSync(directory, { recursive: true, force: true })
})

describe("production-composed Telegram approval lifecycle", { timeout: 20_000 }, () => {
  useSampleProduct({
    tools: {
      ...ownerRestartTools,
      definitions: [...ownerRestartTools.definitions, resumeDownloadsTool],
      select: (input) => [...ownerRestartTools.select!(input), resumeDownloadsTool],
    },
    acceptance: { marker: () => null, runApproved: (approval, operation) => approvedCall.run(approval, operation) },
  })

  it.each([
    { phase: "live guard", contextRead: 3, terminalState: "drifted" },
    { phase: "dispatch", contextRead: 7, terminalState: "failed" },
  ] as const)("A006 contains authority loss during $phase without reaching the restart handler", async ({ phase, contextRead, terminalState }) => {
    const agentRoot = root()
    const events: LogEvent[] = []
    setRuntimeLogger(createLogger({ sinks: [createInMemoryDurableSink(events)] }))
    const restart = vi.fn()
    const owner = await ownerFixture(agentRoot, restart)
    const api: TelegramBotApi = { stop: vi.fn(), request: vi.fn(async () => ({ message_id: 101 })) }
    let contextReads = 0
    let faultReached = false
    const runtime = createTelegramApprovalRuntime({
      agentName: "caretaker", api, authorizedUserId: "42", authorizedChatId: "42", ...owner.runtimeOptions,
      effects: approvalEffects(agentRoot, api, owner),
      dependencies: {
        agentRoot, acceptanceMarker: () => null, runProvider: async () => ({ outcome: "settled" }),
        getProviderRuntime: async () => {
          // Context reads: definition, policy, guard, definition, policy, preflight, dispatch.
          if (++contextReads === contextRead) {
            faultReached = true
            if (phase === "dispatch") return Promise.reject("provider fixture unavailable")
            const friend = (await owner.friends.get(owner.binding.friendId))!
            await owner.friends.put(friend.id, { ...friend, admissionState: "revoked" })
          }
          return createMinimaxProviderRuntime("MiniMax-M3", { apiKey: "isolated-fixture" })
        },
      },
    })
    const store = openApprovalStore({ databasePath: path.join(agentRoot, "state", "approvals", "approvals.sqlite") })
    try {
      const suspension = await runtime.coordinator(owner).propose(proposalRequest(owner.requestContext))
      const bound = pending(agentRoot)[0]!
      const decision = runtime.transport.handleUpdate(callback(String(bound.approveCallbackData)))
      if (phase === "live guard") {
        await expect(decision).rejects.toThrow("Telegram effect authorization denied: relationship admission is not active or canonical")
      } else {
        await expect(decision).resolves.toMatchObject({ accepted: false })
      }
      expect(faultReached).toBe(true)
      const record = store.read(suspension.approvalId)
      expect(record).toMatchObject({ state: terminalState })
      expect(owner.runtimeContext.house.find).toHaveBeenCalledTimes(phase === "live guard" ? 0 : 1)
      expect(restart).not.toHaveBeenCalled()
      if (phase === "live guard") {
        expect(record?.attemptedAt).toBeNull()
        expect(await owner.friends.get(owner.binding.friendId)).toMatchObject({ admissionState: "revoked" })
      } else {
        expect(record?.attemptedAt).toEqual(expect.any(String))
        expect(events).toContainEqual(expect.objectContaining({
          event: "senses.telegram_approval_authority_unavailable",
          meta: expect.objectContaining({ approvalId: suspension.approvalId, category: "unknown" }),
        }))
      }
    } finally { store.close(); runtime.close() }
  })

  it.each(["before the target lookup", "after the target lookup"] as const)("A006 integration refuses a different current owner %s instead of transplanting the original request", async (timing) => {
    const agentRoot = root()
    setRuntimeLogger(createLogger({ sinks: [createInMemoryDurableSink()] }))
    const restart = vi.fn(async () => ({
      ok: true, data: { container: { id: "container-1", name: "calibre-web" }, beforeState: "running", afterState: "running", observedRestart: true, degraded: false },
    }))
    const owner = await ownerFixture(agentRoot, restart)
    let differentOwner = timing === "before the target lookup"
    const find = owner.runtimeContext.house.find
    owner.runtimeContext.house.find = async (name) => {
      const result = await find(name)
      differentOwner = true
      return result
    }
    const api: TelegramBotApi = { stop: vi.fn(), request: vi.fn(async () => ({ message_id: 101 })) }
    const runtime = createTelegramApprovalRuntime({
      agentName: "caretaker", api, authorizedUserId: "42", authorizedChatId: "42", ...owner.runtimeOptions,
      resolveLiveToolContext: async (record) => {
        const current = await owner.runtimeOptions.resolveLiveToolContext(record)
        if (!differentOwner) return current
        return {
          ...current,
          currentSession: { ...current.currentSession!, friendId: "different-current-owner" },
          context: { ...current.context!, friend: { ...current.context!.friend, id: "different-current-owner" } },
          relationshipAuthorization: {
            ...current.relationshipAuthorization!,
            actor: { ...current.relationshipAuthorization!.actor!, friendId: "different-current-owner" },
          },
        }
      },
      effects: approvalEffects(agentRoot, api, owner),
      dependencies: { agentRoot, acceptanceMarker: () => null, runProvider: async () => ({ outcome: "settled" }) },
    })
    const store = openApprovalStore({ databasePath: path.join(agentRoot, "state", "approvals", "approvals.sqlite") })
    try {
      const heldCalls = { messages: 1, answerOwed: true }
      const suspension = await runtime.coordinator(owner).propose({ ...proposalRequest(owner.requestContext), heldCalls })
      expect(new FileApprovalCheckpointStore(path.join(agentRoot, "state", "approvals", "checkpoints.json")).read(suspension.approvalId)).toMatchObject({ heldCalls })
      const bound = pending(agentRoot)[0]!
      await expect(runtime.transport.handleUpdate(callback(String(bound.approveCallbackData)))).resolves.toMatchObject({ accepted: false })
      expect(store.read(suspension.approvalId)).toMatchObject({ state: "drifted", attemptedAt: null })
      expect(restart).not.toHaveBeenCalled()
    } finally { store.close(); runtime.close() }
  })

  it.each([
    "unchanged owner", "revoked owner", "downgraded trust", "changed initiative", "advanced profile", "removed capability",
    "new ingress", "redacted ingress", "missing session", "corrupt session", "lost marker",
  ])("A006 lets the approved tool check the owner's request once more before it acts: %s", async (change) => {
    const agentRoot = root()
    setRuntimeLogger(createLogger({ sinks: [createInMemoryDurableSink()] }))
    const restart = vi.fn(async () => ({ ok: true }))
    const owner = await ownerFixture(agentRoot, restart)
    let executionContext: ToolContext | undefined
    const beforeRestart = vi.fn(async () => {
      if (!executionContext) throw new Error("fixture did not reach the actual restart handler")
      if (["revoked owner", "downgraded trust", "changed initiative"].includes(change)) {
        const current = (await owner.friends.get(owner.binding.friendId))!
        if (change === "revoked owner") await owner.friends.put(current.id, { ...current, admissionState: "revoked" })
        if (change === "downgraded trust") await owner.friends.put(current.id, { ...current, trustLevel: "friend" })
        if (change === "changed initiative") await owner.friends.put(current.id, { ...current, initiativePolicy: "reactive_only" })
      }
      if (change === "advanced profile" || change === "removed capability") {
        const registryPath = path.join(agentRoot, "tool-profiles.json")
        const registry = JSON.parse(fs.readFileSync(registryPath, "utf8"))
        if (change === "advanced profile") registry.profiles["sample-owner"].version += 1
        else registry.profiles["sample-owner"].toolNames = []
        fs.writeFileSync(registryPath, JSON.stringify(registry))
      }
      if (change === "lost marker") delete executionContext.ownerApproval
      if (change === "new ingress") {
        const ingress = new FileTelegramEffectJournal(path.join(agentRoot, "state", "telegram", "later-ingress"))
        effectStores.push(ingress)
        await recordTelegramEffectsInSession({ store: ingress, sessionPath: owner.sessionPath, artifacts: [], inbound: { text: "A different request", reference: "telegram-inbound:later-request" } })
      }
      if (change === "redacted ingress") {
        const envelope = loadSessionEnvelopeFile(owner.sessionPath)!
        const template = a003RetainedHistoryEnvelope().events.find((event) => event.relations.redactsEventId)!
        const sequence = envelope.events.at(-1)!.sequence + 1
        const marker = {
          ...template, id: `evt-${String(sequence).padStart(6, "0")}`, sequence,
          time: { ...template.time, recordedAt: new Date().toISOString() },
          relations: { ...template.relations, redactsEventId: owner.binding.sessionEventId },
        }
        const events = [...envelope.events, marker]
        expect(isExactRawSessionRedactionMarker(marker, events)).toBe(true)
        fs.writeFileSync(owner.sessionPath, JSON.stringify({ ...envelope, events }))
        expect(selectEffectiveSessionEvents(loadSessionEnvelopeFile(owner.sessionPath)!.events).some((event) => event.id === owner.binding.sessionEventId)).toBe(false)
      }
      if (change === "missing session") fs.unlinkSync(owner.sessionPath)
      if (change === "corrupt session") fs.writeFileSync(owner.sessionPath, "{invalid")
    })
    owner.runtimeContext.house.beforeRestart = beforeRestart
    const api: TelegramBotApi = { stop: vi.fn(), request: vi.fn(async () => ({ message_id: 101 })) }
    const runtime = createTelegramApprovalRuntime({
      agentName: "caretaker", api, authorizedUserId: "42", authorizedChatId: "42", ...owner.runtimeOptions, effects: approvalEffects(agentRoot, api, owner),
      dependencies: {
        agentRoot, acceptanceMarker: () => null, runProvider: async () => ({ outcome: "settled" }),
        executeTool: async (name, args, context) => {
          executionContext = context
          return execTool(name, args, context)
        },
      },
    })
    const store = openApprovalStore({ databasePath: path.join(agentRoot, "state", "approvals", "approvals.sqlite") })
    try {
      const suspension = await runtime.coordinator(owner).propose(proposalRequest(owner.requestContext))
      const bound = pending(agentRoot)[0]!
      let callbackResult: { accepted: boolean } | undefined
      let callbackError: unknown
      try { callbackResult = await runtime.transport.handleUpdate(callback(String(bound.approveCallbackData))) }
      catch (error) { callbackError = error }
      const allowed = change === "unchanged owner"
      const decided = store.read(suspension.approvalId)
      expect(beforeRestart, JSON.stringify({ state: decided?.state, result: decided?.result, reason: decided?.reason })).toHaveBeenCalledOnce()
      expect(restart).toHaveBeenCalledTimes(allowed ? 1 : 0)
      expect(store.read(suspension.approvalId)).toMatchObject({ state: allowed ? "succeeded" : "failed", attemptedAt: expect.any(String) })
      if (allowed) {
        expect(callbackError).toBeUndefined()
        expect(callbackResult?.accepted).toBe(true)
      } else {
        expect(store.read(suspension.approvalId)).toMatchObject({ result: expect.stringMatching(/^error: .+/u), reason: null })
        if (["revoked owner", "downgraded trust", "changed initiative"].includes(change)) {
          expect(callbackError).toBeInstanceOf(Error)
          if (!(callbackError instanceof Error)) throw new Error("fixture expected a visible effect authorization failure")
          expect(callbackError.message).toContain("Telegram effect authorization denied")
        } else if (!["missing session", "corrupt session"].includes(change)) {
          expect(callbackError).toBeUndefined()
          expect(callbackResult?.accepted).toBe(false)
        }
      }
      if (change === "corrupt session") expect(fs.readFileSync(owner.sessionPath, "utf8")).toBe("{invalid")
      expect(Object.keys(store.read(suspension.approvalId)!.ownerBinding!).sort()).toEqual(["friendId", "profileVersion", "requestId", "sessionEventId", "sessionKey"])
    } finally { store.close(); runtime.close() }
  })

  it.each(["interruption", "unproven result"] as const)("A006 records an approved call's %s truthfully and never replays it on another callback or recovery", async (failure) => {
    const agentRoot = root()
    setRuntimeLogger(createLogger({ sinks: [createInMemoryDurableSink()] }))
    const interrupted = failure === "interruption"
    const restart = vi.fn(async () => {
      if (interrupted) throw new Error("handler interrupted after the attempt began")
      return { ok: false, error: "the restart was attempted" }
    })
    const owner = await ownerFixture(agentRoot, restart)
    const api: TelegramBotApi = { stop: vi.fn(), request: vi.fn(async () => ({ message_id: 101 })) }
    const runtime = createTelegramApprovalRuntime({
      agentName: "caretaker", api, authorizedUserId: "42", authorizedChatId: "42", ...owner.runtimeOptions, effects: approvalEffects(agentRoot, api, owner),
      dependencies: { agentRoot, acceptanceMarker: () => null, runProvider: async () => ({ outcome: "settled" }) },
    })
    const store = openApprovalStore({ databasePath: path.join(agentRoot, "state", "approvals", "approvals.sqlite") })
    try {
      const suspension = await runtime.coordinator(owner).propose(proposalRequest(owner.requestContext))
      const data = String(pending(agentRoot)[0]!.approveCallbackData)
      await expect(runtime.transport.handleUpdate(callback(data))).resolves.toMatchObject({ accepted: false })
      const record = store.read(suspension.approvalId)!
      expect(record).toMatchObject({ state: interrupted ? "attempted_indeterminate" : "failed", attemptedAt: expect.any(String), reason: null })
      expect(record.result).toContain(interrupted ? "handler interrupted after the attempt began" : "the restart did not happen")
      expect(restart).toHaveBeenCalledOnce()
      await runtime.transport.handleUpdate(callback(data, "duplicate-after-failure"))
      await runtime.recover()
      await runtime.transport.handleUpdate(callback(data, "duplicate-after-recovery"))
      expect(store.read(suspension.approvalId)).toMatchObject({ state: record.state, attemptedAt: record.attemptedAt })
      expect(restart).toHaveBeenCalledOnce()
    } finally { store.close(); runtime.close() }
  })

  it.each(["valid", "terminal-mac", "terminal-text", "attempt", "message", "missing-record"] as const)(
    "admits only an intact pending terminal control after restart: %s",
    async (change) => {
      const agentRoot = root()
      const owner = await ownerFixture(agentRoot, async () => ({
        ok: true, data: { container: { id: "container-1", name: "calibre-web" }, beforeState: "running", afterState: "running", observedRestart: true, degraded: false },
      }))
      setRuntimeLogger(createLogger({ sinks: [createInMemoryDurableSink()] }))
      const api: TelegramBotApi = {
        stop: vi.fn(),
        request: vi.fn(async (method) => {
          if (method === "sendMessage") return { message_id: 101 }
          if (method === "answerCallbackQuery") throw new TelegramApiError("controlled acknowledgement failure", { status: 503 })
          return true
        }),
      }
      const options = {
        agentName: "caretaker", api, authorizedUserId: "42", authorizedChatId: "42", ...owner.runtimeOptions,
        effects: approvalEffects(agentRoot, api, owner),
        dependencies: {
          agentRoot, now: () => 1_000_000, acceptanceMarker: () => null,
          runProvider: async () => ({ outcome: "settled" as const }),
        },
      }
      const first = createTelegramApprovalRuntime(options)
      let saved: ReturnType<typeof first.transport.listPendingDeliveries>[number]
      try {
        await first.coordinator(owner).propose(proposalRequest(owner.requestContext))
        const initial = first.transport.listPendingDeliveries()[0]!
        await expect(first.transport.handleUpdate(callback(initial.approveCallbackData))).rejects.toThrow("controlled acknowledgement failure")
        saved = structuredClone(first.transport.listPendingDeliveries()[0]!)
        if (!saved.terminal || !saved.decisionAttempt) throw new Error("fixture did not reach a signed terminal")
        expect(saved.terminalMac).toMatch(/^[a-f0-9]{64}$/)
      } finally { first.close() }
      if (change === "terminal-mac") saved.terminalMac = "0".repeat(64)
      if (change === "terminal-text") saved.terminal!.terminalText = "arbitrary replacement content"
      if (change === "attempt") saved.decisionAttempt!.queryIdDigest = "1".repeat(64)
      if (change === "message") saved.messageId = "102"
      if (change === "missing-record") saved.approvalId = "unknown-approval"
      fs.writeFileSync(path.join(agentRoot, "state", "approvals", "telegram-pending.json"), JSON.stringify([saved]))
      const restarted = createTelegramApprovalRuntime(options)
      try {
        const text = saved.terminal!.terminalText
        const result = Promise.resolve().then(() => restarted.isPendingTerminalControl!({
          authorClass: "control", effect: { kind: "edit", messageId: Number(saved.messageId), text },
          idempotencyKey: `approval:${saved.approvalId}:edit:${createHash("sha256").update(text).digest("hex")}`,
        }))
        if (change === "terminal-mac" || change === "terminal-text" || change === "attempt") {
          await expect(result).rejects.toThrow(/persisted .* invalid/)
        } else await expect(result).resolves.toBe(change === "valid")
      } finally { restarted.close() }
    },
  )
  it.each(["approve", "deny"] as const)("recovers a MAC-fenced pre-deadline %s through the real store after transport TTL with signed settlement evidence", async (decision) => {
    const agentRoot = root()
    const clock = { value: 1_000_000 }
    const events: LogEvent[] = []
    setRuntimeLogger(createLogger({ sinks: [createInMemoryDurableSink(events)], now: () => new Date(clock.value) }))
    let messageId = 100
    let mutationCount = 0
    const api: TelegramBotApi = {
      stop: vi.fn(),
      request: vi.fn(async (method) => method === "sendMessage" ? { message_id: ++messageId } : true),
    }
    const owner = await ownerFixture(agentRoot, async () => {
      mutationCount += 1
      return { ok: true, data: { container: { id: "container-1", name: "calibre-web" }, beforeState: "running", afterState: "running", observedRestart: true, degraded: false } }
    })
    const { sessionPath, baseSessionRevision, runtimeOptions: { identityKey } } = owner
    const dependencies = {
      agentRoot,
      now: () => clock.value,
      acceptanceMarker: () => ({ scenarioHandleDigest }),
      runProvider: async (_messages: unknown, callbacks: { onTextChunk(text: string): void }) => {
        callbacks.onTextChunk("Restart observed complete")
        return { outcome: "settled" as const }
      },
    }
    const first = createTelegramApprovalRuntime({
      agentName: "caretaker", api, authorizedUserId: "42", authorizedChatId: "42", ...owner.runtimeOptions, effects: approvalEffects(agentRoot, api, owner), dependencies,
    })
    const suspension = await first.coordinator({ sessionPath, baseSessionRevision }).propose(proposalRequest(owner.requestContext))
    const approvalStateRoot = path.join(agentRoot, "state", "approvals")
    const pendingPath = path.join(approvalStateRoot, "telegram-pending.json")
    const records = pending(agentRoot)
    const record = records[0]!
    const decisionToken = JSON.parse(fs.readFileSync(path.join(approvalStateRoot, "tokens.json"), "utf8"))[suspension.approvalId] as string
    const attemptedAt = Number(record.expiresAt) - 1
    const unsigned = {
      schemaVersion: "telegram-approval-decision-attempt-v1" as const,
      decision,
      queryIdDigest: createHash("sha256").update("query-observed-before-deadline").digest("hex"),
      attemptedAt,
    }
    const macPayload = {
      approvalId: record.approvalId,
      messageId: record.messageId,
      expiresAt: record.expiresAt,
      approveCallbackData: record.approveCallbackData,
      denyCallbackData: record.denyCallbackData,
      acceptanceBinding: record.acceptanceBinding,
      ...unsigned,
    }
    records[0] = { ...record, decisionAttempt: { ...unsigned, evidenceMac: createHmac("sha256", decisionToken).update(JSON.stringify(macPayload)).digest("hex") } }
    fs.writeFileSync(pendingPath, `${JSON.stringify(records)}\n`)
    first.close()

    clock.value = Number(record.expiresAt) + 1
    const restarted = createTelegramApprovalRuntime({
      agentName: "caretaker", api, authorizedUserId: "42", authorizedChatId: "42", ...owner.runtimeOptions, effects: approvalEffects(agentRoot, api, owner), dependencies,
    })
    await restarted.recover()

    expect(mutationCount).toBe(decision === "approve" ? 1 : 0)
    expect(pending(agentRoot)).toEqual([])
    expect(api.request).not.toHaveBeenCalledWith("answerCallbackQuery", expect.anything())
    const settled = events.find((event) => event.event === "telegram.callback_recovery_settled")
    expect(settled?.meta).toMatchObject({
      approvalId: suspension.approvalId,
      callbackAt: attemptedAt,
      acknowledgementState: "indeterminate_after_restart",
      recoveredAt: expect.any(Number),
      decisionAttemptDigest: expect.stringMatching(/^[0-9a-f]{64}$/u),
      accepted: decision === "approve",
      reason: decision === "approve" ? "accepted" : "decision_refused",
      evidenceMac: expect.stringMatching(/^[0-9a-f]{64}$/u),
    })
    expect(settled?.meta.evidenceMac).toBe(telegramApprovalEvidenceMac(identityKey, "telegram.callback_recovery_settled", settled!.meta))
    restarted.close()
  })

  it("denies a restart relayed from the owner's primary agent through the real stores, and it never runs", async () => {
    const agentRoot = root()
    const events: LogEvent[] = []
    setRuntimeLogger(createLogger({ sinks: [createInMemoryDurableSink(events)] }))
    const restart = vi.fn()
    const owner = await ownerFixture(agentRoot, restart)
    const api: TelegramBotApi = { stop: vi.fn(), request: vi.fn(async (method) => (method === "sendMessage" ? { message_id: 101 } : true)) }
    const runtime = createTelegramApprovalRuntime({
      agentName: "caretaker", api, authorizedUserId: "42", authorizedChatId: "42", ...owner.runtimeOptions,
      effects: approvalEffects(agentRoot, api, owner),
      dependencies: { agentRoot, acceptanceMarker: () => null, runProvider: async () => ({ outcome: "settled" }) },
    })
    const store = openApprovalStore({ databasePath: path.join(agentRoot, "state", "approvals", "approvals.sqlite") })
    try {
      const suspension = await runtime.coordinator(owner).propose(proposalRequest(owner.requestContext))
      const decisionToken = new FileApprovalTokenStore(path.join(agentRoot, "state", "approvals", "tokens.json")).get(suspension.approvalId)!
      const routeDid = "did:key:z6MkSyntheticSluggerRoute"
      const relay = { relayToken: approvalRelayToken({ decisionToken, approvalId: suspension.approvalId, routeDid }), routeDid, senderDid: routeDid, envelopeBindingId: "binding-1" }

      await expect(runtime.relayDeny(relay)).resolves.toBe("denied")
      expect(store.read(suspension.approvalId)).toMatchObject({
        state: "denied",
        relayDecision: { actor: "owner-via-relay", senderDid: routeDid, envelopeBindingId: "binding-1", decidedAt: expect.any(String) },
      })
      expect(restart).not.toHaveBeenCalled()
      expect(pending(agentRoot)).toEqual([])
      expect(events).toContainEqual(expect.objectContaining({ event: "senses.telegram_approval_relay_answered", meta: expect.objectContaining({ answer: "denied" }) }))
      // The same answer again finds nothing waiting.
      await expect(runtime.relayDeny(relay)).resolves.toBe("not_pending")
    } finally { store.close(); runtime.close() }
  })

  it("binds a delayed approval through real durable stores, executes once, resumes, delivers, and terminalizes causally", async () => {
    const agentRoot = root()
    const clock = { value: 1_000_000 }
    const events: LogEvent[] = []
    setRuntimeLogger(createLogger({ sinks: [createInMemoryDurableSink(events)], now: () => new Date(clock.value) }))
    let messageId = 100
    let mutationCount = 0
    const api: TelegramBotApi = {
      stop: vi.fn(),
      request: vi.fn(async (method) => {
        if (method === "sendMessage") { clock.value += 1; messageId += 1; return { message_id: messageId } }
        clock.value += 1
        return true
      }),
    }
    const owner = await ownerFixture(agentRoot, async () => {
      mutationCount += 1
      clock.value += 1
      return { ok: true, data: { container: { id: "container-1", name: "calibre-web" }, beforeState: "running", afterState: "running", observedRestart: true, degraded: false } }
    })
    const { sessionPath, baseSessionRevision, runtimeOptions: { identityKey } } = owner
    const runtime = createTelegramApprovalRuntime({
      agentName: "caretaker", api, authorizedUserId: "42", authorizedChatId: "42", ...owner.runtimeOptions, effects: approvalEffects(agentRoot, api, owner),
      dependencies: {
        agentRoot,
        now: () => clock.value,
        acceptanceMarker: () => ({ scenarioHandleDigest }),
        executeTool: async (name, args, context) => {
          expect(context?.relationshipAuthorization).not.toBe(owner.requestContext.relationshipAuthorization)
          expect(context?.relationshipAuthorization).toMatchObject({
            requestId: owner.binding.requestId, profileId: "sample-owner",
            actor: { friendId: owner.binding.friendId, trustLevel: "family", sessionEventId: owner.binding.sessionEventId },
          })
          expect(context).toHaveProperty("ownerApproval", {
            approvalId: suspension.approvalId, agentRoot, sessionPath, ownerBinding: owner.binding,
            argumentDigest: canonicalApprovalArguments({ container: "calibre-web" }).digest,
            target: { id: "container-1", name: "calibre-web" },
          })
          expect(approvedCall.getStore()).toEqual({
            approvalId: suspension.approvalId, argumentDigest: canonicalApprovalArguments({ container: "calibre-web" }).digest,
          })
          return execTool(name, args, context)
        },
        runProvider: async (_messages, callbacks) => {
          clock.value += 1
          callbacks.onTextChunk("Restart observed complete")
          return { outcome: "settled" }
        },
      },
    })
    const suspension = await runtime.coordinator({ sessionPath, baseSessionRevision }).propose(proposalRequest(owner.requestContext))
    const bound = pending(agentRoot)[0]!
    expect(bound).toMatchObject({ approvalId: suspension.approvalId, deliveryState: "bound", messageId: "101" })
    const approvalStateRoot = path.join(agentRoot, "state", "approvals")
    expect(JSON.parse(fs.readFileSync(path.join(approvalStateRoot, "checkpoints.json"), "utf8"))[suspension.approvalId]).toMatchObject({
      checkpointDigest: suspension.checkpointDigest,
      suspendedSessionRevision: suspension.suspendedSessionRevision,
    })
    expect(JSON.parse(fs.readFileSync(path.join(approvalStateRoot, "tokens.json"), "utf8"))).toHaveProperty(suspension.approvalId)

    clock.value = Number(bound.expiresAt) - 120_000
    const result = await runtime.transport.handleUpdate(callback(String(bound.approveCallbackData)))
    expect(result).toMatchObject({ accepted: true, reason: "accepted" })
    expect(mutationCount).toBe(1)
    expect(pending(agentRoot)).toEqual([])
    expect(JSON.parse(fs.readFileSync(path.join(approvalStateRoot, "tokens.json"), "utf8"))).not.toHaveProperty(suspension.approvalId)

    const byName = (name: string) => events.find((event) => event.event === name)!
    const prompt = byName("senses.telegram_approval_prompt_bound")
    const continuation = byName("senses.telegram_approval_continuation_delivered")
    const terminal = byName("telegram.approval_prompt_terminalized")
    const settled = byName("telegram.callback_settled")
    for (const event of [prompt, continuation, terminal, settled]) {
      expect(event.meta.checkpointDigest).toBe(suspension.checkpointDigest)
      expect(event.meta.suspendedSessionRevisionDigest).toBe(createHash("sha256").update(suspension.suspendedSessionRevision).digest("hex"))
      expect(event.meta.evidenceMac).toBe(telegramApprovalEvidenceMac(identityKey, event.event, event.meta))
    }
    expect(Number(settled.meta.callbackAt)).toBeLessThanOrEqual(Number(continuation.meta.deliveredAt))
    expect(Number(continuation.meta.deliveredAt)).toBeLessThanOrEqual(Number(terminal.meta.terminalEditStartedAt))
    expect(Number(terminal.meta.terminalEditStartedAt)).toBeLessThanOrEqual(Number(terminal.meta.terminalizedAt))
    expect([prompt, continuation, terminal, settled].map((event) => events.indexOf(event))).toEqual([...[prompt, continuation, terminal, settled].map((event) => events.indexOf(event))].sort((left, right) => left - right))
    await runtime.transport.handleUpdate(callback(String(bound.approveCallbackData), "query-duplicate"))
    expect(mutationCount).toBe(1)
    runtime.close()
  })

  it("recovers an expired prompt after restart, retries primary and fallback edits, and consumes one authenticated stale tap", async () => {
    const agentRoot = root()
    const clock = { value: 2_000_000 }
    const events: LogEvent[] = []
    setRuntimeLogger(createLogger({ sinks: [(event) => events.push(event)], now: () => new Date(clock.value) }))
    let firstEditAttempt = true
    let mutationCount = 0
    const api = (recovering: boolean): TelegramBotApi => ({
      stop: vi.fn(),
      request: vi.fn(async (method, body) => {
        if (method === "sendMessage") return { message_id: 101 }
        if (method === "editMessageText" && body.parse_mode === "HTML") throw new TelegramApiError("HTML rejected", { status: 400 })
        if (method === "editMessageText" && !recovering && firstEditAttempt) {
          firstEditAttempt = false
          throw new TelegramApiError("fallback unavailable", { status: 503 })
        }
        return true
      }),
    })
    const dependencies = {
      agentRoot,
      now: () => clock.value,
      acceptanceMarker: () => ({ scenarioHandleDigest }),
      runProvider: async () => { throw new Error("expired approval resumed provider work") },
    }
    const owner = await ownerFixture(agentRoot, async () => { mutationCount += 1; throw new Error("expired approval executed") })
    const { sessionPath, baseSessionRevision, runtimeOptions: { identityKey } } = owner
    const firstApi = api(false)
    const first = createTelegramApprovalRuntime({ agentName: "caretaker", api: firstApi, authorizedUserId: "42", authorizedChatId: "42", ...owner.runtimeOptions, effects: approvalEffects(agentRoot, firstApi, owner), dependencies })
    await first.coordinator({ sessionPath, baseSessionRevision }).propose(proposalRequest(owner.requestContext))
    const bound = pending(agentRoot)[0]!
    clock.value = Number(bound.expiresAt)
    await expect(first.transport.reconcileExpired()).rejects.toThrow("fallback unavailable")
    expect(pending(agentRoot)[0]).toMatchObject({ deliveryState: "bound", expiryObservation: {
      schemaVersion: "telegram-approval-expiry-observation-v1", deadlineAt: Number(bound.expiresAt), observedAt: Number(bound.expiresAt),
      evidenceMac: expect.stringMatching(/^[0-9a-f]{64}$/u),
    } })
    first.close()

    const secondApi = api(true)
    const second = createTelegramApprovalRuntime({ agentName: "caretaker", api: secondApi, authorizedUserId: "42", authorizedChatId: "42", ...owner.runtimeOptions, effects: approvalEffects(agentRoot, secondApi, owner), dependencies })
    await second.recover()
    expect(pending(agentRoot)).toEqual([expect.objectContaining({ deliveryState: "terminal_tombstone", messageId: "101" })])
    await second.transport.handleUpdate(callback(String(bound.approveCallbackData), "query-stale"))
    const stale = events.filter((event) => event.event === "telegram.approval_stale_callback_settled")
    expect(stale).toHaveLength(1)
    expect(stale[0]!.meta.evidenceMac).toBe(telegramApprovalEvidenceMac(identityKey, stale[0]!.event, stale[0]!.meta))
    expect(pending(agentRoot)).toEqual([expect.objectContaining({ deliveryState: "terminal_tombstone", staleTap: expect.objectContaining({
      schemaVersion: "telegram-approval-stale-tap-v1", state: "consumed", consumedAt: clock.value,
    }) })])
    await second.transport.handleUpdate(callback(String(bound.approveCallbackData), "query-stale-again"))
    expect(events.filter((event) => event.event === "telegram.approval_stale_callback_settled")).toHaveLength(1)
    expect(mutationCount).toBe(0)
    second.close()
  })

  it("A006 persists the production owner's exact ingress binding without copying authority into startup context", async () => {
    const agentRoot = root()
    const owner = await ownerFixture(agentRoot, vi.fn())
    const api: TelegramBotApi = { stop: vi.fn(), request: vi.fn(async () => ({ message_id: 101 })) }
    const runtime = createTelegramApprovalRuntime({
      agentName: "caretaker", api, authorizedUserId: "42", authorizedChatId: "42", ...owner.runtimeOptions, effects: approvalEffects(agentRoot, api, owner),
      dependencies: { agentRoot, acceptanceMarker: () => null },
    })
    try {
      const suspension = await runtime.coordinator(owner).propose(proposalRequest(owner.requestContext))
      const store = openApprovalStore({ databasePath: path.join(agentRoot, "state", "approvals", "approvals.sqlite") })
      try {
        expect(store.read(suspension.approvalId)).toHaveProperty("ownerBinding", owner.binding)
        expect(owner.runtimeContext.relationshipAuthorization).toBeUndefined()
        expect(loadSessionEnvelopeFile(owner.sessionPath)?.events.find((event) => event.id === owner.binding.sessionEventId))
          .toMatchObject({ role: "user", relations: { references: [owner.binding.requestId] } })
      } finally { store.close() }
    } finally { runtime.close() }
  })

  it.each([
    "missing context", "missing request", "missing session", "different root", "different session path", "different session key",
    "different Friend", "missing session event", "revoked owner", "household role", "removed capability", "unavailable registry",
    "missing stored session", "empty stored session", "corrupt stored session", "missing stored ingress",
  ])("A006 rejects %s before persisting or sending an owner restart proposal", async (change) => {
    const agentRoot = root()
    const owner = await ownerFixture(agentRoot, vi.fn())
    const api: TelegramBotApi = { stop: vi.fn(), request: vi.fn(async () => ({ message_id: 101 })) }
    const runtime = createTelegramApprovalRuntime({
      agentName: "caretaker", api, authorizedUserId: "42", authorizedChatId: "42", ...owner.runtimeOptions, effects: approvalEffects(agentRoot, api, owner),
      dependencies: { agentRoot, acceptanceMarker: () => null },
    })
    const request = proposalRequest(owner.requestContext)
    const current = (await owner.friends.get(owner.binding.friendId))!
    if (change === "missing context") delete request.liveToolContext
    if (change === "missing request") owner.requestContext.relationshipAuthorization = { ...owner.requestContext.relationshipAuthorization!, requestId: undefined }
    if (change === "missing session") delete owner.requestContext.currentSession
    if (change === "different root") owner.requestContext.agentRoot = path.join(agentRoot, "other")
    if (change === "different session path") owner.requestContext.currentSession!.sessionPath = path.join(agentRoot, "other.json")
    if (change === "different session key") owner.requestContext.currentSession!.key = "telegram:other"
    if (change === "different Friend") owner.requestContext.currentSession!.friendId = "other-friend"
    if (change === "missing session event") owner.requestContext.relationshipAuthorization = {
      ...owner.requestContext.relationshipAuthorization!, actor: { ...owner.requestContext.relationshipAuthorization!.actor!, sessionEventId: "evt-999999" },
    }
    if (change === "revoked owner") await owner.friends.put(current.id, { ...current, admissionState: "revoked" })
    if (change === "household role") await owner.friends.put(current.id, { ...current, trustLevel: "friend", initiativePolicy: "request_follow_up_only", capabilityProfileId: "sample-household" })
    if (change === "removed capability") {
      const registryPath = path.join(agentRoot, "tool-profiles.json")
      const registry = JSON.parse(fs.readFileSync(registryPath, "utf8"))
      registry.profiles["sample-owner"].toolNames = []
      fs.writeFileSync(registryPath, JSON.stringify(registry))
    }
    if (change === "unavailable registry") fs.unlinkSync(path.join(agentRoot, "tool-profiles.json"))
    if (change === "missing stored session") fs.unlinkSync(owner.sessionPath)
    if (change === "empty stored session") fs.writeFileSync(owner.sessionPath, "")
    if (change === "corrupt stored session") fs.writeFileSync(owner.sessionPath, "{")
    if (change === "missing stored ingress") {
      const session = JSON.parse(fs.readFileSync(owner.sessionPath, "utf8"))
      session.events = session.events.filter((event: { role: string }) => event.role !== "user")
      fs.writeFileSync(owner.sessionPath, JSON.stringify(session))
    }
    try {
      await expect(runtime.coordinator(owner).propose(request)).rejects.toThrow()
      expect(fs.existsSync(path.join(agentRoot, "state", "approvals", "tokens.json"))).toBe(false)
      expect(api.request).not.toHaveBeenCalled()
    } finally { runtime.close() }
  })

  it.each([
    "legacy binding", "different bound Friend", "different bound request", "different bound event", "different bound session",
    "advanced profile", "removed capability", "missing target", "unavailable target lookup",
    "refused standing grant", "standing grant",
    "revoked owner", "downgraded trust", "changed initiative", "missing callback resolver", "different runtime root",
    "different record session", "changed frozen arguments", "new request", "missing runtime", "late capability removal",
  ])("A006 terminalizes %s before a real owner callback reaches the restart handler", async (change) => {
    const phases = createPhaseTimer(`A006 terminalizes ${change}`, { watchdogMs: 4000 })
    try {
    phases.enter("fixture")
    const agentRoot = root()
    setRuntimeLogger(createLogger({ sinks: [createInMemoryDurableSink()] }))
    const restart = vi.fn(async () => ({ ok: true, data: { container: { id: "container-1", name: "calibre-web" }, beforeState: "running", afterState: "running", observedRestart: true, degraded: false } }))
    const owner = await ownerFixture(agentRoot, restart)
    if (change === "different runtime root") owner.runtimeContext.agentRoot = path.join(agentRoot, "other")
    if (change === "missing runtime") Reflect.deleteProperty(owner.runtimeContext, "house")
    let ownerReads = 0
    const api: TelegramBotApi = { stop: vi.fn(), request: vi.fn(async () => ({ message_id: 101 })) }
    const runtime = createTelegramApprovalRuntime({
      agentName: "caretaker", api, authorizedUserId: "42", authorizedChatId: "42", ...owner.runtimeOptions, effects: approvalEffects(agentRoot, api, owner),
      ...(change === "missing callback resolver" ? { resolveOwnerRelationship: undefined } : {}),
      ...(change === "late capability removal" ? { resolveOwnerRelationship: async (binding: ApprovalOwnerBinding) => {
        const relationship = await owner.runtimeOptions.resolveOwnerRelationship(binding)
        if (++ownerReads === 3) {
          const registryPath = path.join(agentRoot, "tool-profiles.json")
          const registry = JSON.parse(fs.readFileSync(registryPath, "utf8"))
          registry.profiles["sample-owner"].toolNames = []
          fs.writeFileSync(registryPath, JSON.stringify(registry))
        }
        return relationship
      } } : {}),
      dependencies: { agentRoot, acceptanceMarker: () => null, runProvider: async () => ({ outcome: "settled" }) },
    })
    phases.enter("propose")
    const suspension = await runtime.coordinator(owner).propose(proposalRequest(owner.requestContext))
    const databasePath = path.join(agentRoot, "state", "approvals", "approvals.sqlite")
    const store = openApprovalStore({ databasePath })
    try {
      phases.enter("mutate")
      if (change.startsWith("different bound") || change === "legacy binding" || change === "different record session" || change === "changed frozen arguments") {
        const database = new Database(databasePath)
        try {
          const record = store.read(suspension.approvalId)!
          if (change === "legacy binding") delete record.ownerBinding
          if (change === "different bound Friend") record.ownerBinding!.friendId = "another-friend"
          if (change === "different bound request") record.ownerBinding!.requestId = "telegram-inbound:another-request"
          if (change === "different bound event") record.ownerBinding!.sessionEventId = "evt-999999"
          if (change === "different bound session") record.ownerBinding!.sessionKey = "telegram:another-session"
          if (change === "different record session") record.sessionKey = "telegram:another-session"
          if (change === "changed frozen arguments") {
            record.arguments.container = "calibre"
            record.argumentDigest = canonicalApprovalArguments(record.arguments).digest
          }
          database.prepare("UPDATE approval_actions SET record_json = ? WHERE approval_id = ?").run(JSON.stringify(record), record.approvalId)
        } finally { database.close() }
      }
      const roleChanged = ["revoked owner", "downgraded trust", "changed initiative"].includes(change)
      if (roleChanged) {
        const current = (await owner.friends.get(owner.binding.friendId))!
        if (change === "revoked owner") await owner.friends.put(current.id, { ...current, admissionState: "revoked" })
        if (change === "downgraded trust") await owner.friends.put(current.id, { ...current, trustLevel: "friend" })
        if (change === "changed initiative") await owner.friends.put(current.id, { ...current, initiativePolicy: "reactive_only" })
      }
      if (change === "new request") {
        const ingress = new FileTelegramEffectJournal(path.join(agentRoot, "state", "telegram", "new-ingress"))
        effectStores.push(ingress)
        await recordTelegramEffectsInSession({ store: ingress, sessionPath: owner.sessionPath, artifacts: [], inbound: { text: "A new request", reference: "telegram-inbound:new-request" } })
      }
      if (change === "advanced profile" || change === "removed capability") {
        const registryPath = path.join(agentRoot, "tool-profiles.json")
        const registry = JSON.parse(fs.readFileSync(registryPath, "utf8"))
        if (change === "advanced profile") registry.profiles["sample-owner"].version += 1
        else registry.profiles["sample-owner"].toolNames = []
        fs.writeFileSync(registryPath, JSON.stringify(registry))
      }
      const find = vi.mocked(owner.requestContext.house.find)
      if (change === "missing target") find.mockResolvedValue(null)
      if (change === "unavailable target lookup") find.mockRejectedValue(new Error("inventory unavailable"))
      if (change === "standing grant") owner.requestContext.house.standing = standingGrant(agentRoot)
      if (change === "refused standing grant") owner.requestContext.house.standing = { kind: "denied", reason: "the owner wants it off" }
      phases.enter("callback")
      const bound = pending(agentRoot)[0]!
      if (roleChanged) await expect(runtime.transport.handleUpdate(callback(String(bound.approveCallbackData)))).rejects.toThrow("Telegram effect authorization denied")
      else {
        const decision = await runtime.transport.handleUpdate(callback(String(bound.approveCallbackData)))
        expect(decision.accepted).toBe(false)
      }
      phases.enter("verification")
      expect(store.read(suspension.approvalId)).toMatchObject({ state: change === "new request" ? "session_head_changed" : "drifted", attemptedAt: null })
      if (change === "late capability removal") expect(ownerReads).toBeGreaterThanOrEqual(4)
      expect(restart).not.toHaveBeenCalled()
    } finally { phases.enter("cleanup"); store.close(); runtime.close() }
    } catch (error) { throw phases.annotate(error) } finally { phases.done() }
  })

  it.each(["missing", "empty", "corrupt", "without ingress"])("A006 records no attempt when the stored callback session is %s", async (change) => {
    const agentRoot = root()
    setRuntimeLogger(createLogger({ sinks: [createInMemoryDurableSink()] }))
    const restart = vi.fn()
    const owner = await ownerFixture(agentRoot, restart)
    const api: TelegramBotApi = { stop: vi.fn(), request: vi.fn(async () => ({ message_id: 101 })) }
    const runtime = createTelegramApprovalRuntime({
      agentName: "caretaker", api, authorizedUserId: "42", authorizedChatId: "42", ...owner.runtimeOptions, effects: approvalEffects(agentRoot, api, owner),
      dependencies: { agentRoot, acceptanceMarker: () => null, runProvider: async () => { throw new Error("invalid session resumed provider work") } },
    })
    try {
      const suspension = await runtime.coordinator(owner).propose(proposalRequest(owner.requestContext))
      const bound = pending(agentRoot)[0]!
      if (change === "missing") fs.unlinkSync(owner.sessionPath)
      if (change === "empty") fs.writeFileSync(owner.sessionPath, "")
      if (change === "corrupt") fs.writeFileSync(owner.sessionPath, "{")
      if (change === "without ingress") {
        const session = JSON.parse(fs.readFileSync(owner.sessionPath, "utf8"))
        session.events = session.events.filter((event: { role: string }) => event.role !== "user")
        fs.writeFileSync(owner.sessionPath, JSON.stringify(session))
      }
      if (change === "corrupt") {
        await expect(runtime.transport.handleUpdate(callback(String(bound.approveCallbackData)))).rejects.toThrow()
        expect(fs.readFileSync(owner.sessionPath, "utf8")).toBe("{")
      } else await expect(runtime.transport.handleUpdate(callback(String(bound.approveCallbackData)))).resolves.toMatchObject({ accepted: false })
      const store = openApprovalStore({ databasePath: path.join(agentRoot, "state", "approvals", "approvals.sqlite") })
      try { expect(store.read(suspension.approvalId)).toMatchObject({ state: change === "corrupt" ? "drifted" : "session_head_changed", attemptedAt: null }) }
      finally { store.close() }
      expect(restart).not.toHaveBeenCalled()
    } finally { runtime.close() }
  })

  it("A006 preserves an ordinary protected non-restart approval without an owner restart binding", async () => {
    const agentRoot = root()
    setRuntimeLogger(createLogger({ sinks: [createInMemoryDurableSink()] }))
    const owner = await ownerFixture(agentRoot, vi.fn())
    const registryPath = path.join(agentRoot, "tool-profiles.json")
    const registry = JSON.parse(fs.readFileSync(registryPath, "utf8"))
    registry.profiles["sample-owner"].toolNames.push("house_resume_downloads")
    fs.writeFileSync(registryPath, JSON.stringify(registry))
    resumeDownloads.mockClear()
    const api: TelegramBotApi = { stop: vi.fn(), request: vi.fn(async () => ({ message_id: 101 })) }
    const runtime = createTelegramApprovalRuntime({
      agentName: "caretaker", api, authorizedUserId: "42", authorizedChatId: "42", ...owner.runtimeOptions, effects: approvalEffects(agentRoot, api, owner),
      dependencies: { agentRoot, acceptanceMarker: () => null, runProvider: async () => ({ outcome: "settled" }) },
    })
    try {
      const suspension = await runtime.coordinator(owner).propose(proposalRequest(owner.requestContext, "house_resume_downloads", {}))
      const bound = pending(agentRoot)[0]!
      await expect(runtime.transport.handleUpdate(callback(String(bound.approveCallbackData)))).resolves.toMatchObject({ accepted: true })
      expect(resumeDownloads).toHaveBeenCalledOnce()
      expect(owner.runtimeContext.house.restart).not.toHaveBeenCalled()
      const store = openApprovalStore({ databasePath: path.join(agentRoot, "state", "approvals", "approvals.sqlite") })
      try {
        expect(store.read(suspension.approvalId)).toMatchObject({ state: "succeeded", toolName: "house_resume_downloads" })
        expect(store.read(suspension.approvalId)?.ownerBinding).toBeUndefined()
      } finally { store.close() }
    } finally { runtime.close() }
  })

  it.each(["legacy denial", "unavailable after success"])("A006 gives %s continuation explicit denial instead of ambient startup authority", async (change) => {
    const agentRoot = root()
    setRuntimeLogger(createLogger({ sinks: [createInMemoryDurableSink()] }))
    let ownerAvailable = true
    const restart = vi.fn(async () => {
      ownerAvailable = false
      return { ok: true, data: { container: { id: "container-1", name: "calibre-web" }, beforeState: "running", afterState: "running", observedRestart: true, degraded: false } }
    })
    const owner = await ownerFixture(agentRoot, restart)
    const api: TelegramBotApi = { stop: vi.fn(), request: vi.fn(async () => ({ message_id: 101 })) }
    const provider = vi.fn<typeof runAgent>(async (_messages, _callbacks, _channel, _signal, options) => {
      const context = options?.toolContext
      if (!context || !options?.approvalCoordinator) throw new Error("continuation context is unavailable")
      expect(context.ownerApproval).toBeUndefined()
      expect(context.relationshipAuthorization?.advertisedToolNames).toEqual([])
      expect(context.relationshipAuthorization?.authorizedContextScopes).toEqual([])
      expect(context.toolSelection).toEqual({ ordinary: [], engine: [] })
      expect(context.selectCurrentTools?.()).toEqual({ ordinary: [], engine: [] })
      expect(context.context?.friend.id).toBe(owner.binding.friendId)
      expect(options.providerRuntimeOverride?.model).toBe("MiniMax-M3")
      expect(await context.relationshipAuthorization!.authorizeTool("house_restart", { container: "calibre-web" })).toMatchObject({ allowed: false })
      await expect(options.approvalCoordinator.propose(proposalRequest(context))).rejects.toThrow("current owner request")
      return { outcome: "settled" as const }
    })
    const runtime = createTelegramApprovalRuntime({
      agentName: "caretaker", api, authorizedUserId: "42", authorizedChatId: "42", ...owner.runtimeOptions,
      toolContext: owner.requestContext,
      resolveOwnerRelationship: async (binding) => {
        if (!ownerAvailable) throw new Error("current owner producer unavailable")
        return owner.runtimeOptions.resolveOwnerRelationship(binding)
      },
      effects: approvalEffects(agentRoot, api, owner),
      dependencies: { agentRoot, acceptanceMarker: () => null, runProvider: provider },
    })
    try {
      const suspension = await runtime.coordinator(owner).propose(proposalRequest(owner.requestContext))
      if (change === "legacy denial") {
        const database = new Database(path.join(agentRoot, "state", "approvals", "approvals.sqlite"))
        try {
          const row = database.prepare("SELECT record_json FROM approval_actions WHERE approval_id = ?").get(suspension.approvalId) as { record_json: string }
          const record = JSON.parse(row.record_json)
          delete record.ownerBinding
          database.prepare("UPDATE approval_actions SET record_json = ? WHERE approval_id = ?").run(JSON.stringify(record), suspension.approvalId)
        } finally { database.close() }
      }
      const bound = pending(agentRoot)[0]!
      await runtime.transport.handleUpdate(callback(String(change === "legacy denial" ? bound.denyCallbackData : bound.approveCallbackData)))
      expect(provider).toHaveBeenCalledOnce()
      expect(restart).toHaveBeenCalledTimes(change === "legacy denial" ? 0 : 1)
      expect(pending(agentRoot)).toEqual([])
    } finally { runtime.close() }
  })

  it("A006 wires the app callback resolver to the current canonical owner producer", async () => {
    const agentRoot = root()
    const owner = await ownerFixture(agentRoot, vi.fn())
    let runtimeInput: Parameters<typeof createTelegramApprovalRuntime>[0] | undefined
    const app = createTelegramSenseApp({
      ownerSession: sampleOwnerSession,
      agentName: "caretaker", credentials: owner.credentials, ...owner.composition,
      _agentRoot: agentRoot, productContext: owner.runtimeContext, identityKey: owner.runtimeOptions.identityKey,
      api: { request: vi.fn(), stop: vi.fn() }, offsetStore: { load: () => 0, save: vi.fn() },
      acceptanceMarker: () => null, migrateIdentity: async () => undefined,
      createLongPoll: () => ({ pollOnce: vi.fn(), run: vi.fn(), stop: vi.fn() }),
      _createApprovalRuntime: (input) => {
        runtimeInput = input
        return createTelegramApprovalRuntime({ ...input, dependencies: { ...input.dependencies, agentRoot } })
      },
    })
    try {
      expect(runtimeInput?.resolveOwnerRelationship).toBeTypeOf("function")
      const resolve = runtimeInput!.resolveOwnerRelationship!
      const resolved = await resolve(owner.binding)
      expect(resolved.authorizeTool("house_restart", { container: "calibre-web" })).toMatchObject({
        allowed: true, friendId: owner.binding.friendId, profileId: "sample-owner", profileVersion: 3, requestId: owner.binding.requestId,
      })
      await expect(resolve({ ...owner.binding, sessionKey: "telegram:other" })).rejects.toThrow("identity binding")
      const current = (await owner.friends.get(owner.binding.friendId))!
      await owner.friends.put(current.id, { ...current, trustLevel: "friend" })
      await expect(resolve(owner.binding)).rejects.toThrow("identity binding")
    } finally { await app.stop() }
  })

  it.each(["refused standing grant", "standing grant"])("A006 refuses to propose when a %s has removed owner fallback", async (change) => {
    const agentRoot = root()
    const owner = await ownerFixture(agentRoot, vi.fn())
    owner.requestContext.house.standing = change === "standing grant" ? standingGrant(agentRoot) : { kind: "denied", reason: "the owner wants it off" }
    const api: TelegramBotApi = { stop: vi.fn(), request: vi.fn(async () => ({ message_id: 101 })) }
    const runtime = createTelegramApprovalRuntime({
      agentName: "caretaker", api, authorizedUserId: "42", authorizedChatId: "42", ...owner.runtimeOptions, effects: approvalEffects(agentRoot, api, owner),
      dependencies: { agentRoot, acceptanceMarker: () => null },
    })
    try {
      await expect(runtime.coordinator(owner).propose(proposalRequest(owner.requestContext))).rejects.toThrow()
      expect(api.request).not.toHaveBeenCalled()
      expect(fs.existsSync(path.join(agentRoot, "state", "approvals", "tokens.json"))).toBe(false)
    } finally { runtime.close() }
  })

  it("A006 preserves the real owner approval fallback for a standing grant that has lapsed", async () => {
    const agentRoot = root()
    setRuntimeLogger(createLogger({ sinks: [createInMemoryDurableSink()] }))
    const restart = vi.fn(async () => ({ ok: true, data: { container: { id: "container-1", name: "calibre-web" }, beforeState: "running", afterState: "running", observedRestart: true, degraded: false } }))
    const owner = await ownerFixture(agentRoot, restart)
    owner.requestContext.house.standing = standingGrant(agentRoot)
    const api: TelegramBotApi = { stop: vi.fn(), request: vi.fn(async () => ({ message_id: 101 })) }
    const runtime = createTelegramApprovalRuntime({
      agentName: "caretaker", api, authorizedUserId: "42", authorizedChatId: "42", ...owner.runtimeOptions, effects: approvalEffects(agentRoot, api, owner),
      dependencies: { agentRoot, acceptanceMarker: () => null, runProvider: async () => ({ outcome: "settled" }) },
    })
    try {
      await expect(runtime.coordinator(owner).propose(proposalRequest(owner.requestContext))).rejects.toThrow("no longer has owner fallback")
      delete owner.requestContext.house.standing
      await runtime.coordinator(owner).propose(proposalRequest(owner.requestContext))
      const bound = pending(agentRoot)[0]!
      await expect(runtime.transport.handleUpdate(callback(String(bound.approveCallbackData)))).resolves.toMatchObject({ accepted: true })
      expect(restart).toHaveBeenCalledOnce()
    } finally { runtime.close() }
  })

  it("A006 resumes with fresh owner context and creates a separately bound approval without reusing the first effect authority", async () => {
    const agentRoot = root()
    setRuntimeLogger(createLogger({ sinks: [createInMemoryDurableSink()] }))
    const restart = vi.fn(async () => ({ ok: true, data: { container: { id: "container-1", name: "calibre-web" }, beforeState: "running", afterState: "running", observedRestart: true, degraded: false } }))
    const owner = await ownerFixture(agentRoot, restart)
    let messageId = 100
    let nextApprovalId: string | undefined
    const api: TelegramBotApi = { stop: vi.fn(), request: vi.fn(async () => ({ message_id: ++messageId })) }
    const runtime = createTelegramApprovalRuntime({
      agentName: "caretaker", api, authorizedUserId: "42", authorizedChatId: "42", ...owner.runtimeOptions, effects: approvalEffects(agentRoot, api, owner),
      dependencies: {
        agentRoot, acceptanceMarker: () => null,
        runProvider: async (messages, _callbacks, _channel, _signal, options) => {
          expect(options?.toolContext?.relationshipAuthorization).toMatchObject({ requestId: owner.binding.requestId, profileId: "sample-owner" })
          expect(options?.toolContext?.ownerApproval).toBeUndefined()
          if (!options?.toolContext || !options.approvalCoordinator) throw new Error("continuation owner context is unavailable")
          const next = proposalRequest(options.toolContext)
          next.toolCall.id = "call-next"
          next.frozenAssistantMessage.tool_calls![0]!.id = "call-next"
          next.preCallMessages = structuredClone(messages)
          messages.push(next.frozenAssistantMessage)
          const suspended = await options.approvalCoordinator.propose(next)
          nextApprovalId = suspended.approvalId
          return { outcome: "suspended", suspension: { ...suspended, toolCallId: next.toolCall.id } }
        },
      },
    })
    try {
      const first = await runtime.coordinator(owner).propose(proposalRequest(owner.requestContext))
      const bound = pending(agentRoot)[0]!
      await expect(runtime.transport.handleUpdate(callback(String(bound.approveCallbackData)))).resolves.toMatchObject({ accepted: true })
      expect(restart).toHaveBeenCalledOnce()
      expect(nextApprovalId).toBeTypeOf("string")
      expect(nextApprovalId).not.toBe(first.approvalId)
      const store = openApprovalStore({ databasePath: path.join(agentRoot, "state", "approvals", "approvals.sqlite") })
      try {
        expect(store.read(nextApprovalId!)).toMatchObject({ state: "proposed", ownerBinding: owner.binding, toolCallId: "call-next", attemptedAt: null })
      } finally { store.close() }
    } finally { runtime.close() }
  })
})
