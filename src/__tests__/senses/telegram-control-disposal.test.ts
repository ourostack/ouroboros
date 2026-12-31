import * as fs from "node:fs"
import * as net from "node:net"
import * as path from "node:path"
import { afterEach, describe, expect, it, vi } from "vitest"
import { FileFriendStore } from "@ouro.bot/friends"

const mocks = vi.hoisted(() => ({
  root: "",
  request: vi.fn(async (_method: string, _body: Record<string, unknown>) => ({ message_id: 71 })),
  stop: vi.fn(),
  run: vi.fn(async () => { throw new Error("one-shot caller must not poll") }),
}))

vi.mock("../../heart/identity", async (importActual) => ({
  ...await importActual<typeof import("../../heart/identity")>(),
  getAgentRoot: () => mocks.root,
}))
vi.mock("../../heart/runtime-credentials", async (importActual) => ({
  ...await importActual<typeof import("../../heart/runtime-credentials")>(),
  readRuntimeCredentialConfig: () => ({ ok: true, config: {
    telegramAuthorizedUserId: "42", telegramAuthorizedChatId: "42",
  } }),
  readMachineRuntimeCredentialConfig: () => ({ ok: true, config: {} }),
}))
vi.mock("../../senses/telegram-client", async (importActual) => ({
  ...await importActual<typeof import("../../senses/telegram-client")>(),
  createTelegramBotApi: () => ({ request: mocks.request, stop: mocks.stop }),
  createTelegramLongPoll: () => ({ pollOnce: vi.fn(), run: mocks.run, stop: vi.fn() }),
}))

import { sendTelegramExternalEventDecision, sendTelegramOwnerNoticeWithDetail } from "../../senses/telegram"
import { sampleOwnerSession, sampleProduct, useSampleProduct } from "../test-helpers/sample-product"

afterEach(() => {
  vi.useRealTimers()
  vi.unstubAllEnvs()
  vi.restoreAllMocks()
  vi.clearAllMocks()
  fs.rmSync(mocks.root, { recursive: true, force: true })
})

describe("D-007 real one-shot disposal caller", () => {
  // Every Telegram app is offered the owner's control; only a running sense may start it.
  const control = { start: vi.fn(async () => undefined), stop: vi.fn(async () => undefined) }
  useSampleProduct({
    turnContext: async () => ({ agentRoot: mocks.root }),
    senses: { telegram: {
      ...sampleProduct.senses!.telegram!,
      ownerSession: async () => ({ ...sampleOwnerSession, control: () => control }),
      openGateway: async () => ({
        credentials: { botId: "777", authorizedUserId: "42", authorizedChatId: "42" },
        authorityTransport: { api: { request: mocks.request, stop: mocks.stop }, metadataForUpdate: () => null, settleTransport: vi.fn(), downloadFile: vi.fn(), admitChat: vi.fn(), revokeChat: vi.fn() } as never,
      }),
    } },
  })
  it.each([
    ["external event", "accepted"],
    ["external event", "failed"],
    ["owner notice", "accepted"],
    ["owner notice", "failed"],
  ] as const)("preserves the resident through %s %s delivery and native transient-app cleanup", async (kind, outcome) => {
    // Owner messages are held 23:00-08:00 Los Angeles time (proactive pacing); pin midday there so this test passes at any hour and on any machine.
    vi.stubEnv("TZ", "America/Los_Angeles")
    vi.useFakeTimers({ toFake: ["Date"], shouldAdvanceTime: true, now: new Date("2026-10-20T19:00:00.000Z") })
    mocks.root = fs.mkdtempSync("/tmp/d007-send-")
    // Starting the Telegram app reads the owner route from agent.json: the sample agent's own, which names none.
    fs.copyFileSync(path.join(__dirname, "../../../src/__tests__/fixtures/sample-product/bundle.ouro/agent.json"), path.join(mocks.root, "agent.json"))
    fs.writeFileSync(path.join(mocks.root, "tool-profiles.json"), JSON.stringify({ version: 2, profiles: {
      "sample-owner": { version: 1, contextScopes: ["household.private"], toolNames: [], effectScopes: ["telegram.owner_event", "telegram.proactive"] },
      "sample-household": { version: 1, contextScopes: ["own_requests"], toolNames: [], effectScopes: ["telegram.request_return"] },
    } }))
    const friends = new FileFriendStore(path.join(mocks.root, "friends"))
    const now = new Date().toISOString()
    await friends.put("owner", {
      id: "owner", name: "Owner fixture", trustLevel: "family", admissionState: "active", initiativePolicy: "proactive",
      capabilityProfileId: "sample-owner", externalIds: [{ provider: "telegram-user", externalId: "42", tenantId: "777", linkedAt: now }],
      tenantMemberships: [], toolPreferences: {}, notes: {}, totalTokens: 0, createdAt: now, updatedAt: now, schemaVersion: 1,
    })
    // The control the running sense serves the owner from, which the one-shot app must leave alone.
    const socketPath = path.join(mocks.root, "control.sock")
    const resident = net.createServer((socket) => socket.end("resident"))
    await new Promise<void>((resolve, reject) => { resident.once("error", reject).listen(socketPath, resolve) })
    const before = fs.lstatSync(socketPath, { bigint: true })
    if (outcome === "failed") mocks.request.mockRejectedValueOnce(new Error("isolated transport failure"))
    try {
      const delivery = kind === "external event"
        ? sendTelegramExternalEventDecision("caretaker", { source: "fixture", eventId: "owned", generation: 1, text: "Fixture receipt." })
        : sendTelegramOwnerNoticeWithDetail("caretaker", { noticeId: "fixture", text: "Fixture receipt." })
      if (outcome === "failed") await expect(delivery).rejects.toThrow("isolated transport failure")
      else await expect(delivery).resolves.toEqual({
        status: "sent",
        ...(kind === "external event" ? { effectKey: 'external-event:["fixture","owned",1]' } : { reached: "owner" }),
        detail: "Sent to the owner; the owner may not have seen it yet.",
      })
      expect(mocks.request).toHaveBeenCalledTimes(1)
      expect(mocks.request.mock.calls[0]![0]).toBe("sendMessage")
      expect(mocks.request.mock.calls[0]![1]).toMatchObject({ chat_id: "42", text: "Fixture receipt.", parse_mode: "HTML" })
      expect(mocks.stop).toHaveBeenCalledTimes(1)
      expect(mocks.run).not.toHaveBeenCalled()
      expect(control.start).not.toHaveBeenCalled()
      expect(fs.lstatSync(socketPath, { bigint: true })).toEqual(before)
      expect(await new Promise((resolve, reject) => {
        net.connect(socketPath).once("error", reject).once("data", (data) => resolve(data.toString()))
      })).toBe("resident")
    } finally { await new Promise((resolve) => resident.close(resolve)) }
  })
})
