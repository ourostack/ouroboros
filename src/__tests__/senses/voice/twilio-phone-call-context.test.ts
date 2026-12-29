import * as fs from "fs/promises"
import * as path from "path"
import type { FriendRecord } from "@ouro.bot/friends"
import { afterEach, describe, expect, it, vi } from "vitest"
import { closeWebSocketServer, loopbackWebSocketServer } from "../../test-helpers/loopback-websocket-server"
import type { TwilioPhoneBridgeOptions } from "../../../senses/voice/twilio-phone"
import { computeOpenAIWebhookSignature, writeTwilioOutboundCallJob } from "../../../senses/voice/twilio-phone"
import { CALLER, LINE, cleanupFixtures, closers, fixture, start, tokenFrom } from "./twilio-auth-fixture"
import { voiceTestOptions, waitForVoice } from "./voice-waits"

afterEach(cleanupFixtures)

const ROBIN = "7d0f3a52-1111-4222-8333-944445555666"
const FULL = "TN-Validation-Passed-A"
const SIP_SECRET = `whsec_${Buffer.from("call-context-secret").toString("base64")}`

interface Heard { friendId: string; trust: string; name: string; tools?: string[] }
type Phone = Awaited<ReturnType<typeof fixture>>
type Call = { callSid: string; from?: string; stir?: string }

function record(overrides: Partial<FriendRecord> = {}): FriendRecord {
  return {
    id: ROBIN, name: "Robin Vale", role: "primary", trustLevel: "family", connections: [],
    externalIds: [{ provider: "imessage-handle", externalId: CALLER, linkedAt: "2026-09-09T00:00:00Z" }],
    tenantMemberships: [], toolPreferences: {}, notes: {}, totalTokens: 0,
    createdAt: "2026-09-09T00:00:00Z", updatedAt: "2026-09-09T00:00:00Z", schemaVersion: 1, kind: "human", ...overrides,
  } as FriendRecord
}

const friendsDir = (f: Phone) => path.join(f.outputDir, "slugger.ouro", "friends")
const storedFriends = async (f: Phone) => (await fs.readdir(friendsDir(f))).filter((name) => name.endsWith(".json")).sort()

async function phone(overrides: Partial<TwilioPhoneBridgeOptions> = {}, friends: FriendRecord[] = [record()]): Promise<Phone> {
  const f = await fixture(overrides)
  await fs.mkdir(friendsDir(f), { recursive: true })
  for (const friend of friends) await fs.writeFile(path.join(friendsDir(f), `${friend.id}.json`), JSON.stringify(friend))
  return f
}

const incoming = (f: Phone, call: Call) => f.post("/voice/twilio/incoming", {
  CallSid: call.callSid, To: LINE, From: call.from ?? CALLER, ...(call.stir ? { StirVerstat: call.stir } : {}),
})

function fromInstructions(session: { instructions?: string; tools?: Array<{ name: string }> }): Heard {
  const match = String(session.instructions).match(/friendId=([^,]+), trust=([^,]+)/)
  return {
    friendId: match?.[1] ?? "", trust: match?.[2] ?? "",
    name: String(session.instructions).includes("Robin") ? "Robin Vale" : "",
    tools: (session.tools ?? []).map((tool) => tool.name),
  }
}

function fromTurn(f: Phone, index = 0): Heard {
  const request = f.runSenseTurn.mock.calls[index]![0] as unknown as { friendId: string; person?: FriendRecord }
  return { friendId: request.friendId, trust: request.person?.trustLevel ?? "", name: request.person?.name ?? "" }
}

interface Path {
  options: () => Promise<Partial<TwilioPhoneBridgeOptions>>
  heard: (f: Phone, call: Call) => Promise<Heard>
}

const updates: Array<Record<string, unknown>> = []
const accepts: Array<Record<string, unknown>> = []

const PATHS: Record<string, Path> = {
  "OpenAI SIP": {
    options: async () => {
      accepts.length = 0
      return {
        conversationEngine: "openai-sip",
        openaiRealtime: { apiKey: "openai-secret", websocketUrl: "ws://127.0.0.1:9/v1/realtime" },
        openaiSip: {
          projectId: "proj_test", webhookPath: "/voice/sip", webhookSecret: SIP_SECRET,
          websocketBaseUrl: "ws://127.0.0.1:9/v1/realtime", apiBaseUrl: "https://api.openai.test/v1",
          fetch: vi.fn(async (url: RequestInfo | URL, init?: RequestInit) => {
            if (String(url).endsWith("/accept")) accepts.push(JSON.parse(String(init?.body)) as Record<string, unknown>)
            return new Response("", { status: 200 })
          }),
        },
      } as unknown as Partial<TwilioPhoneBridgeOptions>
    },
    heard: async (f, call) => {
      const uri = String((await incoming(f, call)).body).match(/<Sip>([^<]+)<\/Sip>/)![1]!.replace(/&amp;/g, "&")
      const sip_headers = [...new URL(uri.replace(/^sip:/, "sip://")).searchParams].map(([name, value]) => ({ name, value }))
      const payload = JSON.stringify({ type: "realtime.call.incoming", data: { call_id: `call_${call.callSid}`, sip_headers } })
      const timestamp = String(Math.floor(Date.now() / 1_000))
      const webhookId = `wh_${call.callSid}`
      await f.server.bridge.handle({
        method: "POST", path: "/voice/sip", body: payload,
        headers: { "webhook-id": webhookId, "webhook-timestamp": timestamp, "webhook-signature": `v1,${computeOpenAIWebhookSignature({ secret: SIP_SECRET, webhookId, timestamp, payload })}` },
      })
      await waitForVoice(() => expect(accepts).toHaveLength(1))
      return fromInstructions(accepts[0]!)
    },
  },
  "Media Stream with Realtime": {
    options: async () => {
      updates.length = 0
      const { server, url } = await loopbackWebSocketServer()
      closers.push(() => closeWebSocketServer(server))
      server.on("connection", (socket) => socket.on("message", (raw) => {
        const event = JSON.parse(String(raw)) as { type: string; session?: Record<string, unknown> }
        if (event.type === "session.update") updates.push(event.session!)
      }))
      return { conversationEngine: "openai-realtime", openaiRealtime: { apiKey: "openai-secret", websocketUrl: url } } as Partial<TwilioPhoneBridgeOptions>
    },
    heard: async (f, call) => {
      const twiml = (await incoming(f, call)).body
      const socket = await f.connect()
      socket.send(start(call.callSid, { OuroToken: tokenFrom(twiml) }))
      await waitForVoice(() => expect(updates.some((session) => String(session.instructions).includes("friendId="))).toBe(true))
      return fromInstructions(updates.find((session) => String(session.instructions).includes("friendId="))!)
    },
  },
  "Media Stream with turns": {
    options: async () => ({ greetingPrebufferMs: 0 }),
    heard: async (f, call) => {
      const twiml = (await incoming(f, call)).body
      await waitForVoice(() => expect(f.runSenseTurn).toHaveBeenCalledTimes(1))
      const greeted = fromTurn(f)
      f.runSenseTurn.mockClear()
      // The stream has no greeting of its own here, so it runs a turn as whoever it takes the caller for.
      const socket = await f.connect()
      const { nonce, mint } = await pendingCall(f, call)
      socket.send(start(call.callSid, { OuroToken: mint(nonce) }))
      expect(tokenFrom(twiml)).toBeTruthy()
      await waitForVoice(() => expect(f.runSenseTurn).toHaveBeenCalled())
      expect(fromTurn(f)).toEqual(greeted)
      return greeted
    },
  },
  "recorded turns": {
    options: async () => ({ transportMode: "record-play" }),
    heard: async (f, call) => {
      await incoming(f, call)
      const greeted = fromTurn(f)
      await f.post("/voice/twilio/recording", {
        CallSid: call.callSid, RecordingSid: `RE${call.callSid}`, RecordingUrl: "https://api.twilio.com/Recordings/RE1", From: call.from ?? CALLER, To: LINE,
      })
      const answered = fromTurn(f, 1)
      expect(answered).toEqual(greeted)
      return answered
    },
  },
}

async function pendingCall(f: Phone, call: Call) {
  const { mint, record: admit } = await import("./twilio-auth-fixture")
  const nonce = admit(f.pending, call.callSid, { from: call.from ?? CALLER, ...(call.stir ? { stirVerstat: call.stir } : {}) })
  return { nonce, mint: (value: string) => mint({ callSid: call.callSid, nonce: value }) }
}

describe.each(Object.entries(PATHS))("who a call is with: %s", voiceTestOptions, (_name, route) => {
  it.each([undefined, "TN-Validation-Passed-B", "TN-Validation-Passed-A-Diverted", "TN-Validation-Failed-A"])("keeps its own context when the carrier says %s", async (stir) => {
    const f = await phone(await route.options())
    const heard = await route.heard(f, { callSid: "CAone", stir })

    expect(heard.friendId).not.toBe(ROBIN)
    expect(heard.trust).toBe("acquaintance")
    expect(heard.name).not.toBe("Robin Vale")
    if (heard.tools) expect(heard.tools).not.toContain("shell")
    expect(await storedFriends(f)).toEqual([`${ROBIN}.json`])
  })

  it("uses the friend's record when the carrier vouches for the number", async () => {
    const f = await phone(await route.options())
    const heard = await route.heard(f, { callSid: "CAtwo", stir: FULL })

    expect(heard).toMatchObject({ friendId: ROBIN, trust: "family", name: "Robin Vale" })
    if (heard.tools) expect(heard.tools).toContain("shell")
  })
})

describe("a call that isn't with a friend on file", voiceTestOptions, () => {
  const recorded = PATHS["recorded turns"]!

  it("gives an unconfirmed number nobody has a stranger's record and stores nothing", async () => {
    const f = await phone(await recorded.options())
    const heard = await recorded.heard(f, { callSid: "CAthree", from: "+15550001111" })

    expect(heard).toEqual({ friendId: "voice-caller-CAthree", trust: "stranger", name: "Unconfirmed caller" })
    expect(await storedFriends(f)).toEqual([`${ROBIN}.json`])
  })

  it("gives a call with no number its own record", async () => {
    const f = await phone(await recorded.options())
    const heard = await recorded.heard(f, { callSid: "CAfour", from: "anonymous", stir: FULL })

    expect(heard).toMatchObject({ friendId: "voice-caller-CAfour", trust: "stranger" })
  })

  it("keeps a stranger's record for a confirmed number nobody has", async () => {
    const f = await phone(await recorded.options())
    const heard = await recorded.heard(f, { callSid: "CAfive", from: "+15550001111", stir: FULL })

    expect(heard.trust).toBe("stranger")
    expect(await storedFriends(f)).toEqual([`${ROBIN}.json`, `${heard.friendId}.json`].sort())
  })

  it("gives a call its own record when the agent has no friends yet", async () => {
    const f = await phone(await recorded.options(), [])
    const heard = await recorded.heard(f, { callSid: "CAsix", stir: FULL })

    expect(heard).toMatchObject({ friendId: "voice-caller-CAsix", trust: "stranger" })
    expect(await storedFriends(f)).toEqual([])
  })

  it("gives the call its own record when the friends can't be read", async () => {
    const f = await phone(await recorded.options())
    await fs.rm(friendsDir(f), { recursive: true })
    await fs.writeFile(friendsDir(f), "not a folder")
    const heard = await recorded.heard(f, { callSid: "CAseven", stir: FULL })

    expect(heard).toMatchObject({ friendId: "voice-caller-CAseven", trust: "stranger" })
  })

  it("keeps a friend's conversation out of an unconfirmed call, and tells the agent not to guess", async () => {
    const f = await phone(await recorded.options())
    await incoming(f, { callSid: "CAeight" })
    await incoming(f, { callSid: "CAnine", stir: FULL })

    const [own, friend] = f.runSenseTurn.mock.calls.map((call) => call[0] as unknown as { sessionKey: string; userMessage: string })
    expect(own!.sessionKey).toContain("voice-caller-CAeight")
    expect(own!.userMessage).toContain("don't guess a name")
    expect(friend!.sessionKey).toContain(ROBIN)
    expect(friend!.userMessage).not.toContain("don't guess a name")
  })

  it("still runs a call the agent places as the friend it called", async () => {
    const f = await phone(await recorded.options())
    await writeTwilioOutboundCallJob(f.outputDir, {
      schemaVersion: 1, outboundId: "out-1", agentName: "slugger", friendId: ROBIN,
      to: CALLER, from: LINE, reason: "say hello", createdAt: "2026-09-09T00:00:00Z",
    })
    await f.post("/voice/twilio/outgoing/out-1", { CallSid: "CAten", To: CALLER, From: LINE })

    expect(f.runSenseTurn.mock.calls[0]![0]).toMatchObject({ friendId: ROBIN })
    expect(f.runSenseTurn.mock.calls[0]![0]).not.toHaveProperty("person")
  })
})
