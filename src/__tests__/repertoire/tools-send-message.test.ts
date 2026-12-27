import { describe, it, expect, vi, beforeEach } from "vitest"

vi.mock("fs", () => ({
  existsSync: vi.fn(),
  readFileSync: vi.fn(),
  writeFileSync: vi.fn(),
  readdirSync: vi.fn(),
  mkdirSync: vi.fn(),
}))

vi.mock("child_process", () => ({
  execSync: vi.fn(),
  spawnSync: vi.fn(),
}))

vi.mock("../../repertoire/skills", () => ({
  listSkills: vi.fn(),
  loadSkill: vi.fn(),
}))


const mockRunPrivateRuntimeTurn = vi.fn()
const mockRequestInnerWake = vi.fn()
const mockRequestPrivateWake = vi.fn()
const mockReadPrivateRuntimeConfig = vi.fn()
const mockSendProactiveBlueBubblesMessageToSession = vi.fn()
const mockSendProactiveTeamsMessageToSession = vi.fn()
const mockSendTelegramAwaitFollowUp = vi.fn()
const mockSendTeamsOffTurn = vi.fn()
const mockPlaceConfiguredTwilioPhoneCall = vi.fn()

vi.mock("../../senses/private-runtime", () => ({
  runPrivateRuntimeTurn: (...args: any[]) => mockRunPrivateRuntimeTurn(...args),
}))

vi.mock("../../heart/daemon/socket-client", () => ({
  requestInnerWake: (...args: any[]) => mockRequestInnerWake(...args),
  requestPrivateWake: (...args: any[]) => mockRequestPrivateWake(...args),
}))

vi.mock("../../heart/daemon/agent-discovery", () => ({
  readPrivateRuntimeConfig: (...args: any[]) => mockReadPrivateRuntimeConfig(...args),
}))

vi.mock("../../senses/bluebubbles", () => ({
  sendProactiveBlueBubblesMessageToSession: (...args: any[]) =>
    mockSendProactiveBlueBubblesMessageToSession(...args),
}))

vi.mock("../../senses/teams", () => ({
  sendProactiveTeamsMessageToSession: (...args: any[]) =>
    mockSendProactiveTeamsMessageToSession(...args),
}))

vi.mock("../../senses/teams-off-turn", () => ({
  sendTeamsOffTurn: (...args: any[]) => mockSendTeamsOffTurn(...args),
}))

vi.mock("../../senses/telegram", () => ({
  sendTelegramAwaitFollowUp: (...args: any[]) => mockSendTelegramAwaitFollowUp(...args),
}))

vi.mock("../../senses/voice/twilio-phone-runtime", () => ({
  placeConfiguredTwilioPhoneCall: (...args: any[]) =>
    mockPlaceConfiguredTwilioPhoneCall(...args),
}))

const mockDeliverToAgentPeer = vi.fn()
vi.mock("../../repertoire/tools-a2a", async (importOriginal) => ({
  ...await importOriginal() as any,
  deliverToAgentPeer: (...args: any[]) => mockDeliverToAgentPeer(...args),
}))

const mockEmitNervesEvent = vi.fn()
vi.mock("../../nerves/runtime", () => ({
  emitNervesEvent: (...args: any[]) => mockEmitNervesEvent(...args),
}))

vi.mock("../../heart/identity", () => ({
  getAgentRoot: vi.fn(() => "/mock/agent-root"),
  getAgentName: vi.fn(() => "testagent"),
  loadAgentConfig: vi.fn(() => ({
    provider: "anthropic",
    context: { maxTokens: 80000, contextMargin: 20 },
    phrases: { thinking: [], tool: [], followup: [] },
  })),
  DEFAULT_AGENT_CONTEXT: { maxTokens: 80000, contextMargin: 20 },
}))

const mockCreateObligation = vi.fn()
vi.mock("../../arc/obligations", async (importOriginal) => ({
  ...await importOriginal() as any,
  createReturnObligation: (...args: any[]) => mockCreateObligation(...args),
  generateObligationId: vi.fn(() => "1709900001000-testid"),
}))

import * as fs from "fs"
import { expectedCappedContent, expectedTruncationMarker, makeOversizedAgentContent } from "../helpers/content-cap"

beforeEach(() => {
  vi.mocked(fs.existsSync).mockReset()
  vi.mocked(fs.readFileSync).mockReset()
  vi.mocked(fs.writeFileSync).mockReset()
  vi.mocked(fs.readdirSync).mockReset()
  vi.mocked(fs.mkdirSync).mockReset()
  mockRunPrivateRuntimeTurn.mockReset()
  mockRequestInnerWake.mockReset()
  mockRequestPrivateWake.mockReset()
  mockReadPrivateRuntimeConfig.mockReset()
  mockReadPrivateRuntimeConfig.mockReturnValue({ autoStart: true, source: "privateRuntime" })
  mockSendProactiveBlueBubblesMessageToSession.mockReset()
  mockSendProactiveTeamsMessageToSession.mockReset()
  mockSendTeamsOffTurn.mockReset()
  mockSendTelegramAwaitFollowUp.mockReset()
  mockSendTelegramAwaitFollowUp.mockResolvedValue({
    status: "delivered_now",
    detail: "sent to the exact request-bound Telegram chat",
  })
  mockPlaceConfiguredTwilioPhoneCall.mockReset()
  mockPlaceConfiguredTwilioPhoneCall.mockResolvedValue({
    outboundId: "outbound-test",
    callSid: "CAOUT",
    status: "queued",
    webhookUrl: "https://voice.example.test/voice/agents/testagent/twilio/outgoing/outbound-test",
    statusCallbackUrl: "https://voice.example.test/voice/agents/testagent/twilio/outgoing/outbound-test/status",
  })
  mockRequestInnerWake.mockResolvedValue(null)
  mockEmitNervesEvent.mockReset()
  mockCreateObligation.mockReset()
})

describe("send_message tool", () => {
  beforeEach(() => {
    vi.resetModules()
  })

  function makeTrustedBlueBubblesTurnContext(overrides: Partial<any> = {}): any {
    return {
      currentSession: {
        friendId: "friend-uuid-1",
        channel: "bluebubbles",
        key: "chat:any;-;ari@icloud.com",
        sessionPath: "/mock/agent-root/state/sessions/friend-uuid-1/bluebubbles/chat.json",
      },
      context: {
        friend: {
          id: "friend-uuid-1",
          name: "Ari",
          trustLevel: "friend",
          externalIds: [],
          tenantMemberships: [],
          toolPreferences: {},
          notes: {},
          totalTokens: 0,
          createdAt: "2026-03-14T00:00:00.000Z",
          updatedAt: "2026-03-14T00:00:00.000Z",
          schemaVersion: 1,
        },
        channel: {
          channel: "bluebubbles",
          senseType: "open",
          availableIntegrations: [],
          supportsMarkdown: true,
          supportsStreaming: true,
          supportsRichCards: false,
          maxMessageLength: 1000,
        },
      },
      ...overrides,
    }
  }

  function makeTrustedTeamsTurnContext(overrides: Partial<any> = {}): any {
    return {
      currentSession: {
        friendId: "friend-uuid-1",
        channel: "teams",
        key: "ari-thread",
        sessionPath: "/mock/agent-root/state/sessions/friend-uuid-1/teams/ari-thread.json",
      },
      context: {
        friend: {
          id: "friend-uuid-1",
          name: "Ari",
          trustLevel: "friend",
          externalIds: [],
          tenantMemberships: [],
          toolPreferences: {},
          notes: {},
          totalTokens: 0,
          createdAt: "2026-03-14T00:00:00.000Z",
          updatedAt: "2026-03-14T00:00:00.000Z",
          schemaVersion: 1,
        },
        channel: {
          channel: "teams",
          senseType: "open",
          availableIntegrations: [],
          supportsMarkdown: true,
          supportsStreaming: true,
          supportsRichCards: false,
          maxMessageLength: 1000,
        },
      },
      botApi: { id: "bot-123" },
      ...overrides,
    }
  }

  function mockVoiceFriendRecord(overrides: Partial<any> = {}): any {
    const record = {
      id: "friend-uuid-1",
      name: "Ari",
      trustLevel: "friend",
      externalIds: [
        {
          provider: "imessage-handle",
          externalId: "+15551234567",
          linkedAt: "2026-03-14T00:00:00.000Z",
        },
      ],
      tenantMemberships: [],
      toolPreferences: {},
      notes: {},
      totalTokens: 0,
      createdAt: "2026-03-14T00:00:00.000Z",
      updatedAt: "2026-03-14T00:00:00.000Z",
      schemaVersion: 1,
      ...overrides,
    }
    vi.mocked(fs.existsSync).mockImplementation((filePath) =>
      String(filePath).endsWith("/friends/friend-uuid-1.json"),
    )
    vi.mocked(fs.readdirSync).mockReturnValue(["friend-uuid-1.json"] as any)
    vi.mocked(fs.readFileSync).mockReturnValue(JSON.stringify(record))
    return record
  }

  it("is registered in baseToolDefinitions", async () => {
    const { baseToolDefinitions } = await import("../../repertoire/tools-base")
    const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")
    expect(tool).toBeDefined()
    expect(tool!.tool.function.parameters).toMatchObject({
      type: "object",
      required: expect.arrayContaining(["friendId", "channel", "content"]),
    })
  })

  it.each(["a2a", "mcp"])("sends to an agent friend over A2A on channel %s, and reports what the peer did with it", async (channel) => {
    mockDeliverToAgentPeer.mockReset().mockResolvedValue({ status: "delivered_now", detail: "message delivered to Slugger" })
    vi.mocked(fs.existsSync).mockReturnValue(true)
    const { baseToolDefinitions } = await import("../../repertoire/tools-base")
    const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!
    const result = await tool.handler({ friendId: "agent-1", channel, content: "hello peer" }, makeTrustedBlueBubblesTurnContext())
    expect(mockDeliverToAgentPeer).toHaveBeenCalledWith({ agentName: "testagent", agentRoot: "/mock/agent-root", friendId: "agent-1", content: "Ari (friend) asked me to pass this on: hello peer" })
    expect(result).toContain("message delivered to Slugger")
    expect(fs.writeFileSync).not.toHaveBeenCalled()
  })

  it("writes a pending message file", async () => {
    const { baseToolDefinitions } = await import("../../repertoire/tools-base")
    const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!

    const result = await tool.handler({
      friendId: "friend-uuid-1",
      channel: "cli",
      content: "hey, how's the build going?",
    })

    expect(fs.mkdirSync).toHaveBeenCalledWith(
      "/mock/agent-root/state/pending/friend-uuid-1/cli/session",
      { recursive: true },
    )
    expect(fs.writeFileSync).toHaveBeenCalledWith(
      expect.stringMatching(/^\/mock\/agent-root\/state\/pending\/friend-uuid-1\/cli\/session\/\d+-.+\.json$/),
      expect.any(String),
    )
    // Verify the written content
    const written = JSON.parse(vi.mocked(fs.writeFileSync).mock.calls[0][1] as string)
    expect(written.from).toBe("testagent")
    expect(written.content).toBe("hey, how's the build going?")
    expect(written.channel).toBe("cli")
    expect(result).toContain("queued")
  })

  it("uses custom key when provided", async () => {
    const { baseToolDefinitions } = await import("../../repertoire/tools-base")
    const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!

    await tool.handler({
      friendId: "friend-uuid-1",
      channel: "teams",
      key: "thread-42",
      content: "check this out",
    })

    expect(fs.mkdirSync).toHaveBeenCalledWith(
      "/mock/agent-root/state/pending/friend-uuid-1/teams/thread-42",
      { recursive: true },
    )
  })

  it("defaults key to 'session'", async () => {
    const { baseToolDefinitions } = await import("../../repertoire/tools-base")
    const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!

    await tool.handler({
      friendId: "friend-uuid-1",
      channel: "cli",
      content: "hello",
    })

    expect(fs.mkdirSync).toHaveBeenCalledWith(
      "/mock/agent-root/state/pending/friend-uuid-1/cli/session",
      { recursive: true },
    )
  })

  it("includes timestamp in pending file content", async () => {
    const { baseToolDefinitions } = await import("../../repertoire/tools-base")
    const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!

    await tool.handler({
      friendId: "friend-uuid-1",
      channel: "cli",
      content: "time check",
    })

    const written = JSON.parse(vi.mocked(fs.writeFileSync).mock.calls[0][1] as string)
    expect(written.timestamp).toBeDefined()
    expect(typeof written.timestamp).toBe("number")
  })

  it("keeps generic outreach on truthful queued status instead of echoing the full outbound body", async () => {
    const { baseToolDefinitions } = await import("../../repertoire/tools-base")
    const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!

    const longContent = "a".repeat(100)
    const result = await tool.handler({
      friendId: "friend-uuid-1",
      channel: "cli",
      content: longContent,
    })

    expect(result.toLowerCase()).toContain("queued for later")
    expect(result).not.toContain("a".repeat(100))
  })

  it("delivers immediately for a trusted explicit cross-chat request instead of only pretending the message queued", async () => {
    const { baseToolDefinitions } = await import("../../repertoire/tools-base")
    const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!
    mockSendProactiveBlueBubblesMessageToSession.mockResolvedValue({ delivered: true })

    const result = await tool.handler({
      friendId: "group-uuid",
      channel: "bluebubbles",
      key: "chat:any;+;project-group-123",
      content: "tell the group the plan changed",
    }, {
      currentSession: {
        friendId: "friend-uuid-1",
        channel: "bluebubbles",
        key: "chat:any;-;ari@icloud.com",
        sessionPath: "/mock/agent-root/state/sessions/friend-uuid-1/bluebubbles/chat.json",
      },
      context: {
        friend: {
          id: "friend-uuid-1",
          name: "Ari",
          trustLevel: "friend",
          externalIds: [],
          tenantMemberships: [],
          toolPreferences: {},
          notes: {},
          totalTokens: 0,
          createdAt: "2026-03-14T00:00:00.000Z",
          updatedAt: "2026-03-14T00:00:00.000Z",
          schemaVersion: 1,
        },
        channel: {
          channel: "bluebubbles",
          senseType: "open",
          availableIntegrations: [],
          supportsMarkdown: true,
          supportsStreaming: true,
          supportsRichCards: false,
          maxMessageLength: 1000,
        },
      } as any,
    } as any)

    expect(result).toContain("delivered")
    expect(result).not.toContain("queued for delivery")
    expect(mockSendProactiveBlueBubblesMessageToSession).toHaveBeenCalledWith(expect.objectContaining({
      friendId: "group-uuid",
      sessionKey: "chat:any;+;project-group-123",
      text: "Ari (friend) asked me to pass this on: tell the group the plan changed",
      intent: "explicit_cross_chat",
      authorizingSession: expect.objectContaining({
        friendId: "friend-uuid-1",
        channel: "bluebubbles",
        key: "chat:any;-;ari@icloud.com",
        trustLevel: "friend",
      }),
    }))
    expect(fs.writeFileSync).not.toHaveBeenCalled()
  })

  it("lets a private-runtime turn intentionally send a BlueBubbles message through the explicit send_message path", async () => {
    const { baseToolDefinitions } = await import("../../repertoire/tools-base")
    const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!
    mockSendProactiveBlueBubblesMessageToSession.mockResolvedValue({ delivered: true })

    const result = await tool.handler({
      friendId: "friend-uuid-1",
      channel: "bluebubbles",
      key: "chat:any;-;ari@icloud.com",
      content: "intentional note from inner",
    }, {
      currentSession: {
        friendId: "self",
        channel: "inner",
        key: "dialog",
        sessionPath: "/mock/agent-root/state/sessions/self/inner/dialog.json",
      },
      context: {
        friend: {
          id: "self",
          name: "Slugger",
          trustLevel: "self",
          externalIds: [],
          tenantMemberships: [],
          toolPreferences: {},
          notes: {},
          totalTokens: 0,
          createdAt: "2026-03-14T00:00:00.000Z",
          updatedAt: "2026-03-14T00:00:00.000Z",
          schemaVersion: 1,
        },
        channel: {
          channel: "inner",
          senseType: "internal",
          availableIntegrations: [],
          supportsMarkdown: true,
          supportsStreaming: true,
          supportsRichCards: false,
          maxMessageLength: 1000,
        },
      } as any,
    } as any)

    expect(result).toContain("delivered")
    expect(mockSendProactiveBlueBubblesMessageToSession).toHaveBeenCalledWith(expect.objectContaining({
      friendId: "friend-uuid-1",
      sessionKey: "chat:any;-;ari@icloud.com",
      text: "intentional note from inner",
      intent: "generic_outreach",
      authorizingSession: undefined,
    }))
    expect(fs.writeFileSync).not.toHaveBeenCalled()
  })

  it("lets a private-runtime turn intentionally send a Telegram message through the existing Telegram effect journal", async () => {
    const { baseToolDefinitions } = await import("../../repertoire/tools-base")
    const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!

    const result = await tool.handler({
      friendId: "friend-uuid-1",
      channel: "telegram",
      key: "telegram_777_42",
      content: "intentional note from inner",
    }, {
      currentSession: {
        friendId: "self",
        channel: "inner",
        key: "dialog",
        sessionPath: "/mock/agent-root/state/sessions/self/inner/dialog.json",
      },
      context: {
        friend: {
          id: "self",
          name: "Ouro Butler",
          trustLevel: "self",
          externalIds: [],
          tenantMemberships: [],
          toolPreferences: {},
          notes: {},
          totalTokens: 0,
          createdAt: "2026-03-14T00:00:00.000Z",
          updatedAt: "2026-03-14T00:00:00.000Z",
          schemaVersion: 1,
        },
        channel: {
          channel: "inner",
          senseType: "internal",
          availableIntegrations: [],
          supportsMarkdown: true,
          supportsStreaming: true,
          supportsRichCards: false,
          maxMessageLength: 1000,
        },
      } as any,
    } as any)

    expect(result).toContain("delivered")
    expect(mockSendTelegramAwaitFollowUp).toHaveBeenCalledWith("testagent", expect.objectContaining({
      friendId: "friend-uuid-1",
      channel: "telegram",
      key: "telegram:777:42",
      content: "intentional note from inner",
      intent: "generic_outreach",
      requestId: expect.stringMatching(/^send-message:/u),
      deliveryId: expect.stringMatching(/^send-message:/u),
    }))
    expect(fs.writeFileSync).not.toHaveBeenCalled()
  })

  it("returns a blocked result when an untrusted asking chat tries to force explicit cross-chat delivery", async () => {
    const { baseToolDefinitions } = await import("../../repertoire/tools-base")
    const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!

    const result = await tool.handler({
      friendId: "group-uuid",
      channel: "bluebubbles",
      key: "chat:any;+;project-group-123",
      content: "tell the group the plan changed",
    }, {
      currentSession: {
        friendId: "friend-uuid-2",
        channel: "bluebubbles",
        key: "chat:any;-;new-person@icloud.com",
        sessionPath: "/mock/agent-root/state/sessions/friend-uuid-2/bluebubbles/chat.json",
      },
      context: {
        friend: {
          id: "friend-uuid-2",
          name: "New Person",
          trustLevel: "acquaintance",
          externalIds: [],
          tenantMemberships: [],
          toolPreferences: {},
          notes: {},
          totalTokens: 0,
          createdAt: "2026-03-14T00:00:00.000Z",
          updatedAt: "2026-03-14T00:00:00.000Z",
          schemaVersion: 1,
        },
        channel: {
          channel: "bluebubbles",
          senseType: "open",
          availableIntegrations: [],
          supportsMarkdown: true,
          supportsStreaming: true,
          supportsRichCards: false,
          maxMessageLength: 1000,
        },
      } as any,
    } as any)

    expect(result.toLowerCase()).toContain("blocked")
    expect(fs.writeFileSync).not.toHaveBeenCalled()
    expect(mockSendProactiveBlueBubblesMessageToSession).not.toHaveBeenCalled()
  })

  it("reports queued-for-later truthfully when live cross-chat delivery is unavailable", async () => {
    const { baseToolDefinitions } = await import("../../repertoire/tools-base")
    const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!

    const result = await tool.handler({
      friendId: "friend-uuid-3",
      channel: "cli",
      key: "session",
      content: "carry this over later",
    }, {
      currentSession: {
        friendId: "friend-uuid-1",
        channel: "bluebubbles",
        key: "chat:any;-;ari@icloud.com",
        sessionPath: "/mock/agent-root/state/sessions/friend-uuid-1/bluebubbles/chat.json",
      },
      context: {
        friend: {
          id: "friend-uuid-1",
          name: "Ari",
          trustLevel: "friend",
          externalIds: [],
          tenantMemberships: [],
          toolPreferences: {},
          notes: {},
          totalTokens: 0,
          createdAt: "2026-03-14T00:00:00.000Z",
          updatedAt: "2026-03-14T00:00:00.000Z",
          schemaVersion: 1,
        },
        channel: {
          channel: "bluebubbles",
          senseType: "open",
          availableIntegrations: [],
          supportsMarkdown: true,
          supportsStreaming: true,
          supportsRichCards: false,
          maxMessageLength: 1000,
        },
      } as any,
    } as any)

    expect(result.toLowerCase()).toContain("queued")
    expect(result.toLowerCase()).not.toContain("delivered now")
    expect(fs.writeFileSync).toHaveBeenCalledWith(
      expect.stringMatching(/^\/mock\/agent-root\/state\/pending\/friend-uuid-3\/cli\/session\/\d+-.+\.json$/),
      expect.any(String),
    )
  })

  it("reports a blocked result when bluebubbles cannot resolve a routable target", async () => {
    const { baseToolDefinitions } = await import("../../repertoire/tools-base")
    const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!
    mockSendProactiveBlueBubblesMessageToSession.mockResolvedValue({ delivered: false, reason: "missing_target" })

    const result = await tool.handler({
      friendId: "group-uuid",
      channel: "bluebubbles",
      key: "chat:any;+;missing-group",
      content: "tell the group this could not route",
    }, makeTrustedBlueBubblesTurnContext())

    expect(result.toLowerCase()).toContain("blocked")
    expect(result).toContain("could not resolve a routable target")
    expect(fs.writeFileSync).not.toHaveBeenCalled()
  })

  it("returns a blocked result without queuing when bluebubbles reports blocked_meta_content", async () => {
    const { baseToolDefinitions } = await import("../../repertoire/tools-base")
    const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!
    mockSendProactiveBlueBubblesMessageToSession.mockResolvedValue({ delivered: false, reason: "blocked_meta_content" })

    const result = await tool.handler({
      friendId: "group-uuid",
      channel: "bluebubbles",
      key: "chat:any;+;project-group-123",
      content: "[surfaced from private runtime] should not leak",
    }, makeTrustedBlueBubblesTurnContext())

    expect(result.toLowerCase()).toContain("blocked")
    expect(result).toContain("blocked: contains internal meta markers")
    expect(result).toMatch(/ \(code: delivery-blocked\)$/)
    expect(fs.writeFileSync).not.toHaveBeenCalled()
  })

  it("reports a failed result, not a queued one, when the BlueBubbles server is on another account", async () => {
    const { baseToolDefinitions } = await import("../../repertoire/tools-base")
    const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!
    mockSendProactiveBlueBubblesMessageToSession.mockResolvedValue({ delivered: false, reason: "host_account_refused" })

    const result = await tool.handler({
      friendId: "group-uuid",
      channel: "bluebubbles",
      key: "chat:any;+;project-group-123",
      content: "this live send is refused",
    }, makeTrustedBlueBubblesTurnContext())

    expect(result.toLowerCase()).toContain("failed")
    expect(result).toMatch(/ \(code: delivery-failed\)$/)
    expect(result).toContain("not signed in to this agent's account")
    expect(fs.writeFileSync).not.toHaveBeenCalled()
  })

  it("tells the agent why the letters chat refused its text", async () => {
    const { baseToolDefinitions } = await import("../../repertoire/tools-base")
    const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!
    mockSendProactiveBlueBubblesMessageToSession.mockResolvedValue({ delivered: false, reason: "letter_guard", detail: "This message names a letter code. Refer to the letter by its subject instead." })

    const result = await tool.handler({
      friendId: "group-uuid",
      channel: "bluebubbles",
      key: "chat:any;+;project-group-123",
      content: "about L7",
    }, makeTrustedBlueBubblesTurnContext())

    expect(result).toContain("Refer to the letter by its subject instead.")
  })

  it("reports a failed result when bluebubbles live send errors", async () => {
    const { baseToolDefinitions } = await import("../../repertoire/tools-base")
    const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!
    mockSendProactiveBlueBubblesMessageToSession.mockResolvedValue({ delivered: false, reason: "send_error" })

    const result = await tool.handler({
      friendId: "group-uuid",
      channel: "bluebubbles",
      key: "chat:any;+;project-group-123",
      content: "this live send will fail",
    }, makeTrustedBlueBubblesTurnContext())

    expect(result.toLowerCase()).toContain("failed")
    expect(result).toContain("bluebubbles send failed")
    expect(fs.writeFileSync).not.toHaveBeenCalled()
  })

  it("falls back to truthful queued status when bluebubbles live delivery is unavailable", async () => {
    const { baseToolDefinitions } = await import("../../repertoire/tools-base")
    const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!
    mockSendProactiveBlueBubblesMessageToSession.mockResolvedValue({ delivered: false, reason: "trust_skip" })

    const result = await tool.handler({
      friendId: "group-uuid",
      channel: "bluebubbles",
      key: "chat:any;+;project-group-123",
      content: "queue this for the next active turn",
    }, makeTrustedBlueBubblesTurnContext())

    expect(result.toLowerCase()).toContain("queued for later")
    expect(fs.writeFileSync).toHaveBeenCalledWith(
      expect.stringMatching(/^\/mock\/agent-root\/state\/pending\/group-uuid\/bluebubbles\/chat:any;\+\;project-group-123\/\d+-.+\.json$/),
      expect.any(String),
    )
  })

  it("records structured habit send attempts without parsing handler prose", async () => {
    const { baseToolDefinitions } = await import("../../repertoire/tools-base")
    const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!
    const recordSurfaceAttempt = vi.fn()
    const habitSession = { recordSurfaceAttempt } as any

    await tool.handler({
      friendId: "queued-friend",
      channel: "cli",
      key: "session",
      content: "queue this",
    }, { habitSession } as any)

    mockSendProactiveBlueBubblesMessageToSession.mockResolvedValueOnce({ delivered: true })
    await tool.handler({
      friendId: "group-uuid",
      channel: "bluebubbles",
      key: "chat:any;+;project-group-123",
      content: "deliver this",
    }, makeTrustedBlueBubblesTurnContext({ habitSession }))

    mockSendProactiveBlueBubblesMessageToSession.mockResolvedValueOnce({ delivered: false, reason: "missing_target" })
    await tool.handler({
      friendId: "group-uuid",
      channel: "bluebubbles",
      key: "chat:any;+;missing-group",
      content: "this cannot route",
    }, makeTrustedBlueBubblesTurnContext({ habitSession }))

    mockSendProactiveBlueBubblesMessageToSession.mockResolvedValueOnce({ delivered: false, reason: "send_error" })
    await tool.handler({
      friendId: "group-uuid",
      channel: "bluebubbles",
      key: "chat:any;+;project-group-123",
      content: "this will fail",
    }, makeTrustedBlueBubblesTurnContext({ habitSession }))

    expect(recordSurfaceAttempt).toHaveBeenNthCalledWith(1, expect.objectContaining({
      recipient: "queued-friend",
      channel: "cli",
      reason: "status",
      result: "queued",
      rawStatus: "queued_for_later",
    }))
    expect(recordSurfaceAttempt).toHaveBeenNthCalledWith(2, expect.objectContaining({
      recipient: "group-uuid",
      channel: "bluebubbles",
      reason: "status",
      result: "delivered_now",
      rawStatus: "delivered_now",
    }))
    expect(recordSurfaceAttempt).toHaveBeenNthCalledWith(3, expect.objectContaining({
      recipient: "group-uuid",
      channel: "bluebubbles",
      reason: "blocked",
      result: "blocked",
      rawStatus: "blocked",
      error: "bluebubbles could not resolve a routable target for that session",
    }))
    expect(recordSurfaceAttempt).toHaveBeenNthCalledWith(4, expect.objectContaining({
      recipient: "group-uuid",
      channel: "bluebubbles",
      reason: "other",
      result: "failed",
      rawStatus: "failed",
      error: "bluebubbles send failed",
    }))
  })

  it("reports delivered-now truthfully for a trusted explicit teams cross-chat request", async () => {
    const { baseToolDefinitions } = await import("../../repertoire/tools-base")
    const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!
    mockSendProactiveTeamsMessageToSession.mockResolvedValue({ delivered: true })

    const result = await tool.handler({
      friendId: "friend-uuid-4",
      channel: "teams",
      key: "target-thread",
      content: "carry this into Teams right now",
    }, makeTrustedTeamsTurnContext())

    expect(result.toLowerCase()).toContain("delivered")
    expect(result).toContain("sent to the active teams chat now")
    expect(fs.writeFileSync).not.toHaveBeenCalled()
  })

  it.each([
    ["already_sent", "these exact words went to them in the last 15 minutes", "blocked", "repeated"],
    ["duplicate", "so nothing was sent this time and they may not have it; word it differently", "blocked", "withheld"],
    ["backoff", "it reads as a quota, timeout or missing-file error", "blocked", "withheld"],
    ["paused", "they paused notices, so nothing was sent now", "queued", "paused"],
  ])("says nothing was sent when Teams kept the message back as %s", async (suppressed, detail, recorded, rawStatus) => {
    const recordSurfaceAttempt = vi.fn()
    const { baseToolDefinitions } = await import("../../repertoire/tools-base")
    const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!
    mockSendProactiveTeamsMessageToSession.mockResolvedValue({ delivered: true, suppressed })

    const result = await tool.handler({ friendId: "friend-uuid-4", channel: "teams", key: "target-thread", content: "Build 41 finished" }, makeTrustedTeamsTurnContext({ habitSession: { recordSurfaceAttempt } as any }))
    expect(recordSurfaceAttempt).toHaveBeenCalledWith(expect.objectContaining({ result: recorded, rawStatus }))

    expect(result).toContain("not sent now")
    expect(result).toContain(detail)
    expect(result).not.toContain("delivered now")
    expect(fs.writeFileSync).not.toHaveBeenCalled()
  })

  it("reports a blocked result when teams cannot resolve a routable target", async () => {
    const { baseToolDefinitions } = await import("../../repertoire/tools-base")
    const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!
    mockSendProactiveTeamsMessageToSession.mockResolvedValue({ delivered: false, reason: "missing_target" })

    const result = await tool.handler({
      friendId: "friend-uuid-4",
      channel: "teams",
      key: "target-thread",
      content: "this teams send has no route",
    }, makeTrustedTeamsTurnContext())

    expect(result.toLowerCase()).toContain("blocked")
    expect(result).toContain("teams could not resolve a routable target")
    expect(fs.writeFileSync).not.toHaveBeenCalled()
  })

  it("tells the sender a held untested claim was not sent, on teams and bluebubbles", async () => {
    const { baseToolDefinitions } = await import("../../repertoire/tools-base")
    const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!
    const chore = "The proof images were re-attached; whether they show in the app hasn't been tested yet."
    mockSendProactiveTeamsMessageToSession.mockResolvedValue({ delivered: false, reason: "internal_content_blocked" })
    const teamsResult = await tool.handler({ friendId: "friend-uuid-4", channel: "teams", key: "target-thread", content: chore }, makeTrustedTeamsTurnContext())
    expect(teamsResult).toContain("held back, not sent (untested_delivery_claim)")

    mockSendProactiveBlueBubblesMessageToSession.mockResolvedValue({ delivered: false, reason: "internal_content_blocked" })
    const bbResult = await tool.handler({ friendId: "group-uuid", channel: "bluebubbles", key: "chat:any;+;project-group-123", content: chore }, makeTrustedBlueBubblesTurnContext())
    expect(bbResult).toContain("held back, not sent (untested_delivery_claim)")
    expect(fs.writeFileSync).not.toHaveBeenCalled()
  })

  it("reports a failed result when teams live send errors", async () => {
    const { baseToolDefinitions } = await import("../../repertoire/tools-base")
    const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!
    mockSendProactiveTeamsMessageToSession.mockResolvedValue({ delivered: false, reason: "send_error" })

    const result = await tool.handler({
      friendId: "friend-uuid-4",
      channel: "teams",
      key: "target-thread",
      content: "this teams send will fail",
    }, makeTrustedTeamsTurnContext())

    expect(result.toLowerCase()).toContain("failed")
    expect(result).toContain("teams send failed")
    expect(fs.writeFileSync).not.toHaveBeenCalled()
  })

  it("sends now from outside a Teams turn where the Teams sense runs", async () => {
    const { baseToolDefinitions } = await import("../../repertoire/tools-base")
    const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!
    mockSendTeamsOffTurn.mockResolvedValue({ delivered: true })

    const result = await tool.handler({
      friendId: "friend-uuid-4",
      channel: "teams",
      key: "target-thread",
      content: "post this to Ari on Teams",
    }, makeTrustedTeamsTurnContext({ botApi: undefined }))

    expect(result).toContain("sent to the active teams chat now")
    expect(mockSendTeamsOffTurn).toHaveBeenCalledWith(
      expect.objectContaining({ friendId: "friend-uuid-4", key: "target-thread", text: "Ari (friend) asked me to pass this on: post this to Ari on Teams", origin: "send_message" }),
      { agentRoot: "/mock/agent-root" },
    )
    expect(mockSendProactiveTeamsMessageToSession).not.toHaveBeenCalled()
    expect(fs.writeFileSync).not.toHaveBeenCalled()
  })

  it("falls back to truthful queued status when teams live delivery is unavailable", async () => {
    const { baseToolDefinitions } = await import("../../repertoire/tools-base")
    const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!
    const recordSurfaceAttempt = vi.fn()
    mockSendTeamsOffTurn.mockResolvedValue(null)

    const result = await tool.handler({
      friendId: "friend-uuid-4",
      channel: "teams",
      key: "target-thread",
      content: "queue this teams message for later",
    }, makeTrustedTeamsTurnContext({ botApi: undefined, habitSession: { recordSurfaceAttempt } }))

    expect(result.toLowerCase()).toContain("queued for later")
    expect(fs.writeFileSync).toHaveBeenCalledWith(
      expect.stringMatching(/^\/mock\/agent-root\/state\/pending\/friend-uuid-4\/teams\/target-thread\/\d+-.+\.json$/),
      expect.any(String),
    )
    expect(recordSurfaceAttempt).toHaveBeenCalledWith(expect.objectContaining({
      recipient: "friend-uuid-4",
      channel: "teams",
      reason: "status",
      result: "queued",
      rawStatus: "unavailable",
    }))
  })

  it("reports a teams send forwarded to the machine that runs Teams without queueing it here", async () => {
    const { baseToolDefinitions } = await import("../../repertoire/tools-base")
    const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!
    const recordSurfaceAttempt = vi.fn()
    mockSendTeamsOffTurn.mockResolvedValue({ delivered: false, forwardedTo: "aris-mac-mini" })

    const result = await tool.handler({
      friendId: "friend-uuid-4",
      channel: "teams",
      key: "target-thread",
      content: "forward this teams message to the owner",
    }, makeTrustedTeamsTurnContext({ botApi: undefined, habitSession: { recordSurfaceAttempt } }))

    expect(result.toLowerCase()).toContain("queued for later")
    expect(result).toContain("forwarded to aris-mac-mini, which runs Teams; it sends on its next sync, usually within a couple of minutes")
    expect(result).not.toContain("next active turn")
    expect(fs.writeFileSync).not.toHaveBeenCalled()
    expect(recordSurfaceAttempt).toHaveBeenCalledWith(expect.objectContaining({
      channel: "teams",
      result: "queued",
      rawStatus: "forwarded",
    }))
  })

  it("falls back to truthful queued status when teams adapter reports undelivered without a specific reason", async () => {
    const { baseToolDefinitions } = await import("../../repertoire/tools-base")
    const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!
    mockSendProactiveTeamsMessageToSession.mockResolvedValue({ delivered: false })

    const result = await tool.handler({
      friendId: "friend-uuid-4",
      channel: "teams",
      key: "target-thread",
      content: "queue this teams message when the adapter cannot say more",
    }, makeTrustedTeamsTurnContext())

    expect(result.toLowerCase()).toContain("queued for later")
    expect(fs.writeFileSync).toHaveBeenCalledWith(
      expect.stringMatching(/^\/mock\/agent-root\/state\/pending\/friend-uuid-4\/teams\/target-thread\/\d+-.+\.json$/),
      expect.any(String),
    )
  })

  it("places a voice call for send_message channel=voice instead of queuing text", async () => {
    mockVoiceFriendRecord()
    const { baseToolDefinitions } = await import("../../repertoire/tools-base")
    const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!

    const result = await tool.handler({
      friendId: "ari",
      channel: "voice",
      key: "twilio-phone-ari-via-15551234567",
      content: "call Ari and say hello",
      voiceAudioSource: "tone",
      voiceAudioLabel: "hello tone",
      voiceAudioToneHz: "440",
      voiceAudioDurationMs: "80",
    })

    expect(result.toLowerCase()).toContain("delivered now")
    expect(result).toContain("voice call initiated")
    expect(mockPlaceConfiguredTwilioPhoneCall).toHaveBeenCalledWith({
      agentName: "testagent",
      friendId: "friend-uuid-1",
      to: "+15551234567",
      reason: "call Ari and say hello",
      initialAudio: {
        source: "tone",
        label: "hello tone",
        toneHz: 440,
        durationMs: 80,
      },
    })
    expect(fs.writeFileSync).not.toHaveBeenCalled()
  })

  it("blocks send_message channel=voice to untrusted friends without queuing a fallback", async () => {
    mockVoiceFriendRecord({ trustLevel: "stranger" })
    const { baseToolDefinitions } = await import("../../repertoire/tools-base")
    const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!

    const result = await tool.handler({
      friendId: "ari",
      channel: "voice",
      content: "call Ari anyway",
    })

    expect(result.toLowerCase()).toContain("blocked")
    expect(result).toContain("voice calls are limited to trusted friends")
    expect(mockPlaceConfiguredTwilioPhoneCall).not.toHaveBeenCalled()
    expect(fs.writeFileSync).not.toHaveBeenCalled()
  })

  it("blocks send_message channel=voice when no phone number is available", async () => {
    mockVoiceFriendRecord({ externalIds: [] })
    const { baseToolDefinitions } = await import("../../repertoire/tools-base")
    const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!

    const result = await tool.handler({
      friendId: "ari",
      channel: "voice",
      content: "call Ari without a number",
    })

    expect(result.toLowerCase()).toContain("blocked")
    expect(result).toContain("no phone number is available for voice call")
    expect(mockPlaceConfiguredTwilioPhoneCall).not.toHaveBeenCalled()
    expect(fs.writeFileSync).not.toHaveBeenCalled()
  })

  describe("self-routing special case", () => {
    it("routes friendId='self' to private runtime pending dir regardless of channel", async () => {
      const { baseToolDefinitions } = await import("../../repertoire/tools-base")
      const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!

      await tool.handler({
        friendId: "self",
        channel: "teams",
        content: "note to self",
      })

      // Self always routes to private runtime pending dir, NOT to the specified channel
      expect(fs.mkdirSync).toHaveBeenCalledWith(
        "/mock/agent-root/state/pending/self/inner/dialog",
        { recursive: true },
      )
      expect(fs.writeFileSync).toHaveBeenCalledWith(
        expect.stringMatching(/^\/mock\/agent-root\/state\/pending\/self\/inner\/dialog\/\d+-.+\.json$/),
        expect.any(String),
      )
    })

    it("routes friendId='self' with channel='cli' to private runtime pending dir", async () => {
      const { baseToolDefinitions } = await import("../../repertoire/tools-base")
      const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!

      await tool.handler({
        friendId: "self",
        channel: "cli",
        content: "keep this for later",
      })

      // Even when channel is 'cli', self goes to private runtime
      expect(fs.mkdirSync).toHaveBeenCalledWith(
        "/mock/agent-root/state/pending/self/inner/dialog",
        { recursive: true },
      )
    })

    it("routes friendId='self' with channel='bluebubbles' to private runtime pending dir", async () => {
      const { baseToolDefinitions } = await import("../../repertoire/tools-base")
      const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!

      await tool.handler({
        friendId: "self",
        channel: "bluebubbles",
        content: "a thought for myself",
      })

      expect(fs.mkdirSync).toHaveBeenCalledWith(
        "/mock/agent-root/state/pending/self/inner/dialog",
        { recursive: true },
      )
    })

    it("preserves original friendId and channel in the written envelope even when self-routed", async () => {
      const { baseToolDefinitions } = await import("../../repertoire/tools-base")
      const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!

      await tool.handler({
        friendId: "self",
        channel: "teams",
        content: "note to self",
      })

      const written = JSON.parse(vi.mocked(fs.writeFileSync).mock.calls[0][1] as string)
      expect(written.from).toBe("testagent")
      expect(written.friendId).toBe("self")
      expect(written.channel).toBe("teams")
      expect(written.content).toBe("note to self")
    })

    it("caps oversized self-routed pending message content before writing the envelope", async () => {
      const { baseToolDefinitions } = await import("../../repertoire/tools-base")
      const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!
      const oversized = makeOversizedAgentContent("self-routed pending ")

      await tool.handler({
        friendId: "self",
        channel: "inner",
        content: oversized,
      })

      const written = JSON.parse(vi.mocked(fs.writeFileSync).mock.calls[0][1] as string)
      const expected = expectedCappedContent(oversized)
      const marker = expectedTruncationMarker(oversized)
      expect({
        equalsExpected: written.content === expected,
        includesMarker: written.content.includes(marker),
      }).toEqual({ equalsExpected: true, includesMarker: true })
    })

    it("tags outward delegated self-messages with the originating friend session and bridge", async () => {
      const { baseToolDefinitions } = await import("../../repertoire/tools-base")
      const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!

      await tool.handler({
        friendId: "self",
        channel: "bluebubbles",
        content: "think this through",
      }, {
        currentSession: {
          friendId: "friend-uuid-1",
          channel: "bluebubbles",
          key: "chat",
          sessionPath: "/mock/agent-root/state/sessions/friend-uuid-1/bluebubbles/chat.json",
        },
        activeBridges: [
          {
            id: "bridge-1",
            objective: "carry Ari across cli and bluebubbles",
            summary: "same work, two surfaces",
            lifecycle: "active",
            runtime: "idle",
            createdAt: "2026-03-13T20:00:00.000Z",
            updatedAt: "2026-03-13T20:00:00.000Z",
            attachedSessions: [
              {
                friendId: "friend-uuid-1",
                channel: "bluebubbles",
                key: "chat",
                sessionPath: "/mock/agent-root/state/sessions/friend-uuid-1/bluebubbles/chat.json",
              },
            ],
            task: null,
          },
        ],
      } as any)

      const written = JSON.parse(vi.mocked(fs.writeFileSync).mock.calls[0][1] as string)
      expect(written.delegatedFrom).toEqual({
        friendId: "friend-uuid-1",
        channel: "bluebubbles",
        key: "chat",
        bridgeId: "bridge-1",
      })
    })

    it("tags outward delegated self-messages without a bridge id when no active bridge matches", async () => {
      const { baseToolDefinitions } = await import("../../repertoire/tools-base")
      const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!

      await tool.handler({
        friendId: "self",
        channel: "bluebubbles",
        content: "think this through too",
      }, {
        currentSession: {
          friendId: "friend-uuid-1",
          channel: "bluebubbles",
          key: "chat",
          sessionPath: "/mock/agent-root/state/sessions/friend-uuid-1/bluebubbles/chat.json",
        },
        activeBridges: [],
      } as any)

      const written = JSON.parse(vi.mocked(fs.writeFileSync).mock.calls[0][1] as string)
      expect(written.delegatedFrom).toEqual({
        friendId: "friend-uuid-1",
        channel: "bluebubbles",
        key: "chat",
      })
    })

    it("keeps purely inner self-thought private by omitting delegated origin metadata", async () => {
      const { baseToolDefinitions } = await import("../../repertoire/tools-base")
      const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!

      await tool.handler({
        friendId: "self",
        channel: "inner",
        content: "private thought",
      }, {
        currentSession: {
          friendId: "self",
          channel: "inner",
          key: "dialog",
          sessionPath: "/mock/agent-root/state/sessions/self/inner/dialog.json",
        },
      } as any)

      const written = JSON.parse(vi.mocked(fs.writeFileSync).mock.calls[0][1] as string)
      expect(written.delegatedFrom).toBeUndefined()
    })

    it("creates a return obligation with obligationId when delegating from outer session", async () => {
      const { baseToolDefinitions } = await import("../../repertoire/tools-base")
      const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!

      await tool.handler({
        friendId: "self",
        channel: "inner",
        content: "think about penguins",
      }, {
        currentSession: {
          friendId: "friend-uuid-1",
          channel: "bluebubbles",
          key: "chat",
          sessionPath: "/mock/agent-root/state/sessions/friend-uuid-1/bluebubbles/chat.json",
        },
        activeBridges: [],
      } as any)

      expect(mockCreateObligation).toHaveBeenCalledWith(
        "testagent",
        expect.objectContaining({
          id: "1709900001000-testid",
          origin: { friendId: "friend-uuid-1", channel: "bluebubbles", key: "chat" },
          status: "queued",
          delegatedContent: "think about penguins",
        }),
      )

      const written = JSON.parse(vi.mocked(fs.writeFileSync).mock.calls[0][1] as string)
      expect(written.obligationId).toBe("1709900001000-testid")
    })

    it("truncates long delegated content in obligation to 120 characters", async () => {
      const { baseToolDefinitions } = await import("../../repertoire/tools-base")
      const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!

      const longContent = "a".repeat(200)
      await tool.handler({
        friendId: "self",
        channel: "inner",
        content: longContent,
      }, {
        currentSession: {
          friendId: "friend-uuid-1",
          channel: "bluebubbles",
          key: "chat",
          sessionPath: "/mock/agent-root/state/sessions/friend-uuid-1/bluebubbles/chat.json",
        },
        activeBridges: [],
      } as any)

      expect(mockCreateObligation).toHaveBeenCalledWith(
        "testagent",
        expect.objectContaining({
          delegatedContent: "a".repeat(117) + "...",
        }),
      )
    })

    it("does not create an obligation for inner-to-inner self messages", async () => {
      const { baseToolDefinitions } = await import("../../repertoire/tools-base")
      const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!

      await tool.handler({
        friendId: "self",
        channel: "inner",
        content: "private thought",
      }, {
        currentSession: {
          friendId: "self",
          channel: "inner",
          key: "dialog",
          sessionPath: "/mock/agent-root/state/sessions/self/inner/dialog.json",
        },
      } as any)

      expect(mockCreateObligation).not.toHaveBeenCalled()
    })

    it("does NOT self-route when friendId is a regular UUID", async () => {
      const { baseToolDefinitions } = await import("../../repertoire/tools-base")
      const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!

      // existsSync returns true for session dir so name resolution is skipped
      vi.mocked(fs.existsSync).mockReturnValue(true)
      // BB deliverer returns trust_skip so delivery falls through to queuing
      mockSendProactiveBlueBubblesMessageToSession.mockResolvedValue({ delivered: false, reason: "trust_skip" })

      await tool.handler({
        friendId: "friend-uuid-1",
        channel: "bluebubbles",
        content: "hey friend",
      })

      // Regular friend routes to the specified channel, NOT private runtime
      expect(fs.mkdirSync).toHaveBeenCalledWith(
        "/mock/agent-root/state/pending/friend-uuid-1/bluebubbles/session",
        { recursive: true },
      )
    })

    it("self-routing ignores custom key and always uses 'dialog'", async () => {
      const { baseToolDefinitions } = await import("../../repertoire/tools-base")
      const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!

      await tool.handler({
        friendId: "self",
        channel: "cli",
        key: "custom-key",
        content: "internal thought",
      })

      // Self always routes to inner/dialog, ignoring the custom key
      expect(fs.mkdirSync).toHaveBeenCalledWith(
        "/mock/agent-root/state/pending/self/inner/dialog",
        { recursive: true },
      )
    })

    it("confirmation message mentions private attention without exposing the original outward channel", async () => {
      const { baseToolDefinitions } = await import("../../repertoire/tools-base")
      const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!

      const result = await tool.handler({
        friendId: "self",
        channel: "teams",
        content: "keep this",
      })

      // Should indicate inward routing, not the original outward channel
      expect(result).toContain("private attention")
      expect(result).not.toContain("teams")
    })

    it("queues self-route attention without inline provider calls when no daemon wake path is available", async () => {
      const { baseToolDefinitions } = await import("../../repertoire/tools-base")
      const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!

      const result = await tool.handler({
        friendId: "self",
        channel: "cli",
        content: "think about penguins",
      })

      expect(mockRequestPrivateWake).toHaveBeenCalledWith(
        "testagent",
        undefined,
        expect.objectContaining({
          reason: "send_message self-route private attention",
          triggerSource: "send-message-self-route",
          budgetClass: "interactive",
          originRefs: expect.arrayContaining([
            { kind: "tool", id: "send_message" },
            { kind: "pending-queue", id: "self/inner/dialog" },
          ]),
        }),
      )
      expect(mockRequestInnerWake).not.toHaveBeenCalled()
      expect(mockReadPrivateRuntimeConfig).not.toHaveBeenCalled()
      expect(mockRunPrivateRuntimeTurn).not.toHaveBeenCalled()
      expect(result).toBe("i've queued this thought for private attention. it'll come up when my private runtime is free.")
    })

    it("uses canonical private wake when allowed and skips the inline fallback", async () => {
      const { baseToolDefinitions } = await import("../../repertoire/tools-base")
      const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!

      mockRequestPrivateWake.mockResolvedValue({
        ok: true,
        message: "woke private runtime for testagent",
        data: { decision: { result: "allow", idempotencyKey: "self-route-wake" } },
      })

      const result = await tool.handler({
        friendId: "self",
        channel: "cli",
        content: "notice this now",
      })

      expect(mockRequestPrivateWake).toHaveBeenCalledWith(
        "testagent",
        undefined,
        expect.objectContaining({
          reason: "send_message self-route private attention",
          triggerSource: "send-message-self-route",
          budgetClass: "interactive",
          originRefs: expect.arrayContaining([
            { kind: "tool", id: "send_message" },
            { kind: "pending-queue", id: "self/inner/dialog" },
          ]),
        }),
      )
      expect(mockRequestInnerWake).not.toHaveBeenCalled()
      expect(mockRunPrivateRuntimeTurn).not.toHaveBeenCalled()
      expect(result).toBe("i've queued this thought for private attention. it'll come up when my private runtime is free.")
    })

    it("uses the daemon socket from tool context when requesting private wake", async () => {
      const { baseToolDefinitions } = await import("../../repertoire/tools-base")
      const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!

      mockRequestPrivateWake.mockResolvedValue({
        ok: true,
        message: "woke private runtime for testagent",
        data: { decision: { result: "allow", idempotencyKey: "self-route-wake" } },
      })

      await tool.handler({
        friendId: "self",
        channel: "inner",
        content: "notice this on the isolated daemon",
      }, {
        daemonSocketPath: "/tmp/ouroboros-e2e.sock",
      } as any)

      expect(mockRequestPrivateWake).toHaveBeenCalledWith(
        "testagent",
        "/tmp/ouroboros-e2e.sock",
        expect.objectContaining({
          triggerSource: "send-message-self-route",
        }),
      )
      expect(mockRequestInnerWake).not.toHaveBeenCalled()
      expect(mockRunPrivateRuntimeTurn).not.toHaveBeenCalled()
    })

    it("keeps self-route queued without inline provider calls when private wake is denied", async () => {
      const { baseToolDefinitions } = await import("../../repertoire/tools-base")
      const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!

      mockRequestPrivateWake.mockResolvedValue({
        ok: true,
        message: "private-runtime wake denied for testagent: default policy deny",
        data: { decision: { result: "deny", executable: false, deniedReason: "default policy deny" } },
      })

      const result = await tool.handler({
        friendId: "self",
        channel: "cli",
        content: "keep thinking",
      })

      expect(mockRequestPrivateWake).toHaveBeenCalledTimes(1)
      expect(mockRequestInnerWake).not.toHaveBeenCalled()
      expect(mockReadPrivateRuntimeConfig).not.toHaveBeenCalled()
      expect(mockRunPrivateRuntimeTurn).not.toHaveBeenCalled()
      expect(result).toBe("i've queued this thought for private attention. it'll come up when my private runtime is free.")
    })

    it("keeps self-route queued without inline provider calls when private wake rejects", async () => {
      const { baseToolDefinitions } = await import("../../repertoire/tools-base")
      const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!

      mockRequestPrivateWake.mockRejectedValue(new Error("socket unavailable"))

      const result = await tool.handler({
        friendId: "self",
        channel: "cli",
        content: "keep thinking",
      })

      expect(mockRequestPrivateWake).toHaveBeenCalledTimes(1)
      expect(mockRequestInnerWake).not.toHaveBeenCalled()
      expect(mockReadPrivateRuntimeConfig).not.toHaveBeenCalled()
      expect(mockRunPrivateRuntimeTurn).not.toHaveBeenCalled()
      expect(result).toBe("i've queued this thought for private attention. it'll come up when my private runtime is free.")
    })

    it("sets obligationStatus to 'pending' on the envelope when self-routing with delegatedFrom", async () => {
      const { baseToolDefinitions } = await import("../../repertoire/tools-base")
      const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!

      await tool.handler({
        friendId: "self",
        channel: "bluebubbles",
        content: "think this through",
      }, {
        currentSession: {
          friendId: "friend-uuid-1",
          channel: "bluebubbles",
          key: "chat",
          sessionPath: "/mock/agent-root/state/sessions/friend-uuid-1/bluebubbles/chat.json",
        },
        activeBridges: [],
      } as any)

      const written = JSON.parse(vi.mocked(fs.writeFileSync).mock.calls[0][1] as string)
      expect(written.obligationStatus).toBe("pending")
    })

    it("does NOT set obligationStatus when self-routing without delegatedFrom", async () => {
      const { baseToolDefinitions } = await import("../../repertoire/tools-base")
      const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!

      await tool.handler({
        friendId: "self",
        channel: "inner",
        content: "private thought",
      }, {
        currentSession: {
          friendId: "self",
          channel: "inner",
          key: "dialog",
          sessionPath: "/mock/agent-root/state/sessions/self/inner/dialog.json",
        },
      } as any)

      const written = JSON.parse(vi.mocked(fs.writeFileSync).mock.calls[0][1] as string)
      expect(written.obligationStatus).toBeUndefined()
    })

    it("emits repertoire.obligation_created nerves event when obligation is created", async () => {
      const { baseToolDefinitions } = await import("../../repertoire/tools-base")
      const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!

      await tool.handler({
        friendId: "self",
        channel: "bluebubbles",
        content: "reflect on this",
      }, {
        currentSession: {
          friendId: "friend-uuid-1",
          channel: "bluebubbles",
          key: "chat",
          sessionPath: "/mock/agent-root/state/sessions/friend-uuid-1/bluebubbles/chat.json",
        },
        activeBridges: [],
      } as any)

      const obligationEvent = mockEmitNervesEvent.mock.calls.find(
        (call: any[]) => call[0]?.event === "repertoire.obligation_created",
      )
      expect(obligationEvent).toBeDefined()
      expect(obligationEvent![0].component).toBe("repertoire")
      expect(obligationEvent![0].meta).toEqual(expect.objectContaining({
        friendId: "friend-uuid-1",
        channel: "bluebubbles",
        key: "chat",
      }))
    })

    it("does NOT emit obligation_created when self-routing without delegatedFrom", async () => {
      const { baseToolDefinitions } = await import("../../repertoire/tools-base")
      const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!

      await tool.handler({
        friendId: "self",
        channel: "inner",
        content: "private thought",
      }, {
        currentSession: {
          friendId: "self",
          channel: "inner",
          key: "dialog",
          sessionPath: "/mock/agent-root/state/sessions/self/inner/dialog.json",
        },
      } as any)

      const obligationEvent = mockEmitNervesEvent.mock.calls.find(
        (call: any[]) => call[0]?.event === "repertoire.obligation_created",
      )
      expect(obligationEvent).toBeUndefined()
    })

    it("does not inline-run or schedule provider work when already in private context", async () => {
      const { baseToolDefinitions } = await import("../../repertoire/tools-base")
      const tool = baseToolDefinitions.find(d => d.tool.function.name === "send_message")!
      const queueMicrotaskSpy = vi
        .spyOn(globalThis, "queueMicrotask")
        .mockImplementation(() => undefined)

      await tool.handler(
        {
          friendId: "self",
          channel: "inner",
          content: "stay with this",
        },
        {
          currentSession: {
            friendId: "self",
            channel: "inner",
            key: "dialog",
            sessionPath: "/mock/agent-root/state/sessions/self/inner/dialog.json",
          },
          context: {
            friend: { id: "self" } as any,
            channel: { channel: "inner" } as any,
          },
          signin: async () => undefined,
        },
      )

      expect(mockRequestPrivateWake).toHaveBeenCalledWith(
        "testagent",
        undefined,
        expect.objectContaining({
          triggerSource: "send-message-self-route",
        }),
      )
      expect(mockRequestInnerWake).not.toHaveBeenCalled()
      expect(mockReadPrivateRuntimeConfig).not.toHaveBeenCalled()
      expect(queueMicrotaskSpy).not.toHaveBeenCalled()
      expect(mockRunPrivateRuntimeTurn).not.toHaveBeenCalled()
      queueMicrotaskSpy.mockRestore()
    })
  })
})
