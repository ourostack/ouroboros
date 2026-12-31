import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"
import { FileFriendStore, setNervesEmitter, type FriendRecord } from "@ouro.bot/friends"
import { patchRuntimeConfig, resetConfigCache } from "../../heart/config"
import { resetProviderRuntime } from "../../heart/core"
import { getAgentRoot, resetIdentity, setAgentName } from "../../heart/identity"
import { emitNervesEvent } from "../../nerves/runtime"
import { runSenseTurn, type OutwardSenseDelivery } from "../../senses/shared-turn"

const agentName = "friend-turn-regression"
const reply = "Hello from an ordinary turn."

describe("ordinary turns with the published Friends file store", () => {
  let home: string
  let friend: FriendRecord
  let friendsPath: string
  let providerCalls: number

  beforeEach(() => {
    home = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), "ouro-friend-turn-")))
    vi.stubEnv("HOME", home)
    vi.stubEnv("USERPROFILE", home)
    resetIdentity()
    resetConfigCache()
    resetProviderRuntime()
    setAgentName(agentName)
    setNervesEmitter(emitNervesEvent)
    const agentRoot = getAgentRoot(agentName)
    friendsPath = path.join(agentRoot, "friends")
    fs.mkdirSync(friendsPath, { recursive: true })
    fs.writeFileSync(path.join(agentRoot, "agent.json"), JSON.stringify({
      version: 2,
      humanFacing: { provider: "minimax", model: "MiniMax-M2.5" },
      agentFacing: { provider: "minimax", model: "MiniMax-M2.5" },
      sync: { enabled: false },
    }))
    patchRuntimeConfig({ providers: { minimax: { apiKey: "fictional-test-key" } } })
    const now = new Date().toISOString()
    friend = {
      id: "00000000-0000-4000-8000-000000000001",
      name: "Test Friend",
      trustLevel: "family",
      externalIds: [{ provider: "local", externalId: "test-friend" }],
      tenantMemberships: [],
      toolPreferences: {},
      notes: {},
      totalTokens: 0,
      createdAt: now,
      updatedAt: now,
      schemaVersion: 1,
    }
    // Seed directly so the first store write is the turn's token save, after the provider answered.
    fs.writeFileSync(path.join(friendsPath, `${friend.id}.json`), JSON.stringify(friend))
    providerCalls = 0
    vi.stubGlobal("fetch", vi.fn(async (input: RequestInfo | URL) => {
      const url = input instanceof Request ? input.url : String(input)
      expect(url).toContain("/chat/completions")
      if (++providerCalls > 2) throw new Error("ordinary-turn provider script exhausted")
      const chunks = [
        { choices: [{ index: 0, delta: { role: "assistant", content: reply }, finish_reason: null }] },
        {
          choices: [{ index: 0, delta: {}, finish_reason: "stop" }],
          usage: { prompt_tokens: 100, completion_tokens: 42, total_tokens: 142 },
        },
      ]
      return new Response(chunks.map(chunk => `data: ${JSON.stringify(chunk)}\n\n`).join("") + "data: [DONE]\n\n", {
        headers: { "content-type": "text/event-stream" },
      })
    }))
  })

  afterEach(() => {
    vi.restoreAllMocks()
    vi.unstubAllGlobals()
    vi.unstubAllEnvs()
    resetProviderRuntime()
    resetConfigCache()
    resetIdentity()
    setNervesEmitter(null)
    fs.rmSync(home, { recursive: true, force: true })
  })

  it("delivers ordinary prose and durably accumulates friend tokens across turns", async () => {
    const delivered: OutwardSenseDelivery[] = []
    for (const totalTokens of [42, 84]) {
      const result = await runSenseTurn({
        agentName,
        channel: "cli",
        sessionKey: "ordinary",
        friendId: friend.id,
        person: friend,
        userMessage: "Say hello.",
        disableTools: true,
        latencyMode: "live",
        deliverySink: { onDelivery: delivery => { delivered.push(delivery) } },
      })
      expect(result.response).toBe(reply)
      expect(result.deliveryFailures).toEqual([])
      expect(result.deliveries).toEqual([{ kind: "text", text: reply }])
      const reread = await new FileFriendStore(friendsPath).get(friend.id)
      expect(reread?.totalTokens).toBe(totalTokens)
      expect(fs.readdirSync(friendsPath).filter(name => name.endsWith(".tmp"))).toEqual([])
    }
    expect(providerCalls).toBe(2)
    expect(delivered).toEqual([{ kind: "text", text: reply }, { kind: "text", text: reply }])
  })

  it("propagates a failed friend-record replacement instead of delivering success", async () => {
    const failure = Object.assign(new Error("friend replacement failed"), { code: "EIO" })
    const rename = fs.promises.rename.bind(fs.promises)
    vi.spyOn(fs.promises, "rename").mockImplementation(async (source, target) => {
      if (String(target) === path.join(friendsPath, `${friend.id}.json`)) throw failure
      return rename(source, target)
    })
    const delivered: OutwardSenseDelivery[] = []
    await expect(runSenseTurn({
      agentName,
      channel: "cli",
      sessionKey: "failed-write",
      friendId: friend.id,
      person: friend,
      userMessage: "Say hello.",
      disableTools: true,
      latencyMode: "live",
      deliverySink: { onDelivery: delivery => { delivered.push(delivery) } },
    })).rejects.toBe(failure)
    expect(providerCalls).toBe(1)
    expect(delivered).toEqual([])
    expect((await new FileFriendStore(friendsPath).get(friend.id))?.totalTokens).toBe(0)
    expect(fs.readdirSync(friendsPath).filter(name => name.endsWith(".tmp"))).toEqual([])
  })
})
