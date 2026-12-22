import * as fs from "node:fs"
import * as path from "node:path"
import { afterEach, describe, expect, it, vi } from "vitest"
import { FileFriendStore, getChannelCapabilities } from "@ouro.bot/friends"
import * as hostRuntime from "../../products/root-host-approval-runtime"
import * as admission from "../../senses/telegram-admission"
import * as attachments from "../../senses/telegram-attachments"
import { createProductionTelegramRelationshipComposition, createTelegramSenseApp, readOrCreateTelegramIdentityKey } from "../../senses/telegram"
import { butlerOwnerSession } from "../../products/butler-telegram"
import { selectToolsForChannel } from "../../repertoire/tools"
import { getSenseSessionPath } from "../../senses/shared-turn"
import { loadSessionEnvelopeFile } from "../../heart/session-events"
import { useButlerProduct } from "../test-helpers/butler-product"

// These turns are the Butler's, whose tools come from its product, so the product is loaded as on its image.
useButlerProduct()

const roots: string[] = []
afterEach(() => { vi.restoreAllMocks(); for (const root of roots.splice(0)) fs.rmSync(root, { recursive: true, force: true }) })

async function fixture(enabled = true, duringCreate?: (options: Parameters<typeof hostRuntime.createRootHostApprovalRuntime>[0]) => void, pins: Record<string, string> = {}) {
  const base = path.resolve(".s5-telegram-tests", String(roots.length))
  roots.push(base)
  const agentRoot = path.join(base, "sanctuary.ouro")
  fs.mkdirSync(agentRoot, { recursive: true })
  fs.copyFileSync("deploy/unraid/sanctuary.ouro/tool-profiles.json", path.join(agentRoot, "tool-profiles.json"))
  const friends = new FileFriendStore(path.join(agentRoot, "friends"))
  const now = new Date().toISOString()
  const friend: any = { id: "owner", name: "Ari", trustLevel: "family", admissionState: "active", initiativePolicy: "proactive", capabilityProfileId: "sanctuary-owner", externalIds: [{ provider: "telegram-user", tenantId: "777", externalId: "42", linkedAt: now }], tenantMemberships: [], toolPreferences: {}, notes: {}, totalTokens: 0, createdAt: now, updatedAt: now, schemaVersion: 1 }
  await friends.put(friend.id, friend)
  const credentials = { botId: "777", authorizedUserId: "42", authorizedChatId: "42" }
  const composition = await createProductionTelegramRelationshipComposition("sanctuary", credentials, agentRoot)
  const hostPropose = vi.fn(async () => ({ approvalId: "root", checkpointDigest: "a".repeat(64), suspendedSessionRevision: "b".repeat(64) }))
  const ordinaryPropose = vi.fn(async () => ({ approvalId: "ordinary", checkpointDigest: "a".repeat(64), suspendedSessionRevision: "b".repeat(64) }))
  const host = { coordinator: vi.fn(() => ({ propose: hostPropose })), recover: vi.fn(async () => undefined), handleUpdate: vi.fn(async () => true) }
  const create = vi.spyOn(hostRuntime, "createRootHostApprovalRuntime").mockImplementation((options) => { duringCreate?.(options); return host })
  const ordinary = { coordinator: vi.fn(() => ({ propose: ordinaryPropose })), recover: vi.fn(async () => undefined), close: vi.fn(), transport: { handleUpdate: vi.fn(async () => ({ handled: true })), reconcileExpired: vi.fn(async () => undefined) } }
  const observation: any = { targetHost: "sanctuary", keyId: "issuer", publicKeyDigest: `sha256:${"a".repeat(64)}` }
  const port: any = { pins: { expectedTargetHost: "sanctuary", expectedBotId: "777", expectedOwnerUserId: "42", expectedOwnerChatId: "42", expectedKeyId: "issuer", expectedPublicKeyDigest: `sha256:${"a".repeat(64)}`, ...pins }, refresh: vi.fn(async () => true), isHealthy: vi.fn(() => true), acceptsObservation: vi.fn((value) => value === observation), callbackForUpdate: vi.fn(() => ({ handled: true })) }
  let handlers: any
  let prepared: any
  let turn: any
  const api: any = { request: vi.fn(async () => ({ message_id: 901 })), stop: vi.fn() }
  const runTurn = vi.fn(async (input: any) => {
    turn = input
    const sessionPath = getSenseSessionPath("sanctuary", friend.id, "telegram", input.sessionKey, agentRoot)
    prepared = await input.prepareRunAgentOptions({ runAgentOptions: { toolContext: {
      ...input.toolContext, signin: async () => undefined, agentName: "sanctuary", agentRoot, friendStore: friends,
      context: { friend, channel: getChannelCapabilities("telegram") },
      currentSession: { friendId: friend.id, channel: "telegram", key: input.sessionKey, sessionPath },
    } } })
    return { response: "", deliveries: [], deliveryFailures: [], turnOutcome: "suspended", providerInvocationCount: 1, toolInvocationCount: 0 }
  })
  const transport = { api, settleTransport: vi.fn(), downloadFile: vi.fn(), admitChat: vi.fn(), revokeChat: vi.fn(), metadataForUpdate: vi.fn(() => observation), ...(enabled ? { hostApproval: port } : {}) }
  const app = createTelegramSenseApp({
    ownerSession: butlerOwnerSession,
    agentName: "sanctuary", credentials, ...composition, _agentRoot: agentRoot, identityKey: readOrCreateTelegramIdentityKey(agentRoot),
    authorityTransport: transport,
    approvalRuntime: ordinary as any, productContext: {} as any, _runTurn: runTurn,
    _createInteractiveControl: () => ({ start: vi.fn(), stop: vi.fn() }) as any,
    createLongPoll: (input: any) => { handlers = input; return { run: vi.fn(async () => undefined), stop: vi.fn(), pollOnce: vi.fn() } },
    migrateIdentity: async () => undefined,
  })
  // Each call is a new Telegram message; one update that already has an outcome is not run again.
  let nextUpdateId = 10
  const message = () => { const updateId = nextUpdateId++; return handlers.onMessage({ updateId, messageId: String(updateId + 100), userId: "42", chatId: "42", text: "run id", authority: observation }) }
  return { app, handlers, create, host, port, transport, ordinary, message, observation, friend, friends, agentRoot, api, runTurn, hostPropose, ordinaryPropose, prepared: () => prepared, turn: () => turn }
}

describe("root host Telegram production routing", () => {
  it("registers an existing household contact from its current observation before any ordinary turn", async () => {
    const f = await fixture()
    try {
      await f.friends.put("household", {
        ...f.friend, id: "household", trustLevel: "friend", initiativePolicy: "request_follow_up_only", capabilityProfileId: "sanctuary-household",
        externalIds: [{ provider: "telegram-user", tenantId: "777", externalId: "84", linkedAt: f.friend.createdAt }],
      })
      f.runTurn.mockResolvedValue({ response: "", deliveries: [], deliveryFailures: [] } as never)
      f.transport.admitChat.mockRejectedValueOnce(new Error("gateway unavailable"))
      const incoming = { updateId: 12, messageId: 112, botId: "777", userId: "84", chatId: "84", text: "hello", displayLabel: "Household", hasAttachments: false }
      await expect(f.handlers.onUnknownMessage(incoming)).rejects.toThrow("gateway unavailable")
      expect(f.runTurn).not.toHaveBeenCalled()
      // That message is recorded as failed, so the household Friend's next one is what runs.
      await f.handlers.onUnknownMessage({ ...incoming, updateId: 13, messageId: 113 })
      expect(f.transport.admitChat).toHaveBeenLastCalledWith({ admissionId: expect.stringMatching(/^[a-f0-9]{20}$/u), updateId: 13, userId: "84", chatId: "84" })
      expect(f.runTurn).toHaveBeenCalledOnce()
    } finally { await f.app.stop() }
  })

  it("refuses an unpinned gateway bot and a host proposal before its runtime exists", async () => {
    expect(() => createTelegramSenseApp({ ownerSession: butlerOwnerSession, agentName: "sanctuary", credentials: { authorizedUserId: "42", authorizedChatId: "42" }, authorityTransport: {} as any })).toThrow("pinned bot id")
    const f = await fixture(true, (options) => {
      const coordinator = options.approvalCoordinatorFactory!({ sessionPath: "/uninitialized", baseSessionRevision: "b".repeat(64) })
      expect(() => coordinator.propose({ toolCall: { type: "function", function: { name: "sanctuary_host_execute" } } } as any)).toThrow("coordinator is unavailable")
    })
    await f.app.stop()
  })

  it("revalidates owner continuation coordinates and uses the existing authorized effect delivery", async () => {
    const f = await fixture()
    try {
      await f.message()
      const binding = f.prepared().toolContext.rootHost.binding
      const options = f.create.mock.calls[0]![0]
      for (const key of ["agentRoot", "friendId", "sessionKey", "sessionPath"]) {
        await expect(options.resolveContext({ ...binding, [key]: "changed" })).rejects.toThrow("session changed")
      }
      const resolved = await options.resolveContext(binding)
      await resolved.signin("fixture")
      await options.deliver("root receipt verified", "approval-fixture")
      expect(f.api.request).toHaveBeenCalledWith("sendMessage", expect.objectContaining({ chat_id: "42", text: expect.stringContaining("root receipt verified") }), undefined)
      const get = vi.spyOn(FileFriendStore.prototype, "get").mockResolvedValueOnce(f.friend).mockResolvedValueOnce(null)
      await expect(options.resolveContext(binding)).rejects.toThrow("Friend is unavailable")
      get.mockRestore()
      f.port.acceptsObservation.mockReturnValue(false)
      await f.message()
      expect(f.prepared().toolContext.rootHost).toBeUndefined()
    } finally { await f.app.stop() }
  })

  it("keeps admission registry and tokenless attachment operations on the authority transport", async () => {
    const controller = vi.spyOn(admission, "createTelegramAdmissionController")
    const ingest = vi.spyOn(attachments, "ingestTelegramAttachments").mockResolvedValue({ attachments: [], notices: [] })
    const f = await fixture()
    try {
      const options = controller.mock.calls[0]![0]
      await options.registerCommunication!({ id: "admission-fixture", updateId: 11, userId: "84", chatId: "84" } as any)
      expect(f.transport.admitChat).toHaveBeenCalledWith({ admissionId: "admission-fixture", updateId: 11, userId: "84", chatId: "84" })
      await options.revokeCommunication!({ userId: "84", chatId: "84" })
      expect(f.transport.revokeChat).toHaveBeenCalledWith({ userId: "84", chatId: "84" })
      await f.handlers.onMessage({ updateId: 10, messageId: "110", userId: "42", chatId: "42", text: "run id", authority: f.observation, attachments: [{ fileId: "image", kind: "image", displayName: "image.png" }] })
      expect(ingest).toHaveBeenCalledWith(expect.objectContaining({ downloadFile: f.transport.downloadFile }))
      expect(ingest.mock.calls[0]![0]).not.toHaveProperty("botToken")
    } finally { await f.app.stop() }
  })
  it("binds the owner observation, routes only host proposals, claims callbacks, and recovers separately", async () => {
    const f = await fixture()
    try {
      expect(f.create).toHaveBeenCalledOnce()
      await f.message()
      const ctx = f.prepared().toolContext
      expect(ctx.rootHost.observation).toBe(f.observation)
      expect(selectToolsForChannel(getChannelCapabilities("telegram"), undefined, ctx.context, new Set(["approval-continuation"]), undefined, undefined, ctx).ordinary.map((d) => d.tool.function.name)).toContain("sanctuary_host_execute")
      const coordinator = f.turn().approvalCoordinatorFactory({ sessionPath: ctx.currentSession.sessionPath, baseSessionRevision: "b".repeat(64) })
      await coordinator.propose({ toolCall: { type: "function", function: { name: "sanctuary_host_execute" } } })
      await coordinator.propose({ toolCall: { type: "function", function: { name: "unraid_restart_container" } } })
      expect(f.hostPropose).toHaveBeenCalledOnce()
      expect(f.ordinaryPropose).toHaveBeenCalledOnce()
      expect(await f.handlers.onUpdate({ update_id: 11, callback_query: {} })).toBe(true)
      expect(f.ordinary.transport.handleUpdate).not.toHaveBeenCalled()
      f.host.handleUpdate.mockResolvedValueOnce(false)
      expect(await f.handlers.onUpdate({ update_id: 12, callback_query: {} })).toBe(true)
      expect(f.ordinary.transport.handleUpdate).toHaveBeenCalledOnce()
      const binding = ctx.rootHost.binding
      const resolved = await f.create.mock.calls[0]![0].resolveContext(binding)
      expect(resolved.relationshipAuthorization!.requestId).toBe(binding.requestId)
      expect(resolved.currentSession!.sessionPath).toBe(binding.sessionPath)
      expect(loadSessionEnvelopeFile(binding.sessionPath)).not.toBeNull()
      await f.app.run()
      expect(f.host.recover).toHaveBeenCalledOnce()
      expect(f.ordinary.recover).toHaveBeenCalledOnce()
    } finally { await f.app.stop() }
  })

  it("notes the approval card the root host sends as a send for the message, before it asks for the card", async () => {
    const f = await fixture()
    try {
      const wrapped = f.create.mock.calls[0]![0].port
      const pendingDir = path.join(f.agentRoot, "state", "senses", "telegram", "pending-inbound")
      let notedBeforeCard: boolean | undefined
      f.port.register = vi.fn(async () => {
        if (notedBeforeCard !== undefined) return { registrationId: "root" }
        const entries = fs.readdirSync(pendingDir).map((name) => JSON.parse(fs.readFileSync(path.join(pendingDir, name), "utf8")))
        expect(entries).toHaveLength(1)
        notedBeforeCard = entries[0].spoke
        return { registrationId: "root" }
      })
      f.runTurn.mockImplementationOnce(async () => {
        await wrapped.register({} as never)
        return { response: "", deliveries: [], deliveryFailures: [], turnOutcome: "suspended", providerInvocationCount: 1, toolInvocationCount: 1 }
      })
      await f.message()
      expect(notedBeforeCard).toBe(true)
      expect(fs.readdirSync(path.join(f.agentRoot, "state", "senses", "telegram", "inbound-outcomes")).map((name) =>
        JSON.parse(fs.readFileSync(path.join(f.agentRoot, "state", "senses", "telegram", "inbound-outcomes", name), "utf8")).outcome)).toEqual(["answered"])

      // Outside a message's turn there is nothing to note.
      await wrapped.register({} as never)
      expect(f.port.register).toHaveBeenCalledTimes(2)
      // Everything else goes straight to the root host's port.
      f.port.status = vi.fn(async () => ({ state: "committed" }))
      f.port.execute = vi.fn(async () => undefined)
      expect(wrapped.pins).toBe(f.port.pins)
      expect(await wrapped.refresh()).toBe(true)
      expect(wrapped.isHealthy()).toBe(true)
      expect(wrapped.acceptsObservation(f.observation)).toBe(true)
      expect(wrapped.callbackForUpdate({ update_id: 1 } as never)).toEqual({ handled: true })
      expect(await wrapped.status({ registrationId: "root" } as never)).toEqual({ state: "committed" })
      await wrapped.execute({ registrationId: "root" } as never)
      expect(f.port.execute).toHaveBeenCalledWith({ registrationId: "root" })
    } finally { await f.app.stop() }
  })

  it("gives an owner turn and its later continuation the port the approval runtime was started with, the only one it accepts", async () => {
    const f = await fixture()
    try {
      const options = f.create.mock.calls[0]![0]
      await f.message()
      const { rootHost } = f.prepared().toolContext
      expect(rootHost.port).toBe(options.port)
      expect((await options.resolveContext(rootHost.binding)).rootHost!.port).toBe(options.port)
    } finally { await f.app.stop() }
  })

  it.each([["expectedBotId", "778"], ["expectedOwnerUserId", "43"], ["expectedOwnerChatId", "43"]])("offers no host commands through a gateway whose %s isn't this owner's", async (pin, value) => {
    const f = await fixture(true, undefined, { [pin]: value })
    try {
      expect(f.create).not.toHaveBeenCalled()
      await f.message()
      expect(f.prepared().toolContext.rootHost).toBeUndefined()
      expect(await f.handlers.onUpdate({ update_id: 11, callback_query: {} })).toBe(true)
      expect(f.ordinary.transport.handleUpdate).toHaveBeenCalledOnce()
    } finally { await f.app.stop() }
  })

  it("preserves ordinary routing when the root provider is absent or health cannot authorize the owner", async () => {
    const absent = await fixture(false)
    try {
      expect(absent.create).not.toHaveBeenCalled()
      await absent.message()
      expect(absent.prepared().toolContext.rootHost).toBeUndefined()
      expect(await absent.handlers.onUpdate({ update_id: 11, callback_query: {} })).toBe(true)
      expect(absent.ordinary.transport.handleUpdate).toHaveBeenCalledOnce()
    } finally { await absent.app.stop() }
    const unhealthy = await fixture()
    try {
      unhealthy.port.refresh.mockResolvedValue(false)
      await unhealthy.message()
      expect(unhealthy.prepared().toolContext.rootHost).toBeUndefined()
    } finally { await unhealthy.app.stop() }
  })
})
