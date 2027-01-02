import { describe, expect, it, vi } from "vitest"
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { buildA2AAgentCard } from "../../../a2a/card"
import { parseOuroCommand, runOuroCli, type OuroCliDeps } from "../../../heart/daemon/daemon-cli"

function createMockDeps(overrides: Partial<OuroCliDeps> = {}): OuroCliDeps {
  return {
    socketPath: "/tmp/ouro-test.sock",
    sendCommand: vi.fn().mockResolvedValue({ ok: true, summary: "ok" }),
    startDaemonProcess: vi.fn().mockResolvedValue({ pid: 12345 }),
    writeStdout: vi.fn(),
    checkSocketAlive: vi.fn().mockResolvedValue(true),
    cleanupStaleSocket: vi.fn(),
    fallbackPendingMessage: vi.fn().mockReturnValue("pending"),
    ...overrides,
  }
}

describe("ouro A2A CLI parsing", () => {
  it("parses A2A card, onboard, and serve commands", () => {
    expect(parseOuroCommand(["a2a", "card", "--agent", "slugger", "--base-url", "https://agent.example", "--json"])).toEqual({
      kind: "a2a.card",
      agent: "slugger",
      baseUrl: "https://agent.example",
      json: true,
    })
    expect(parseOuroCommand([
      "a2a",
      "onboard",
      "--agent",
      "slugger",
      "--card-url",
      "https://peer.example/.well-known/agent-card.json",
      "--trust",
      "friend",
      "--name",
      "Peer",
    ])).toEqual({
      kind: "a2a.onboard",
      agent: "slugger",
      cardUrl: "https://peer.example/.well-known/agent-card.json",
      trustLevel: "friend",
      name: "Peer",
    })
    expect(parseOuroCommand([
      "a2a",
      "serve",
      "--agent",
      "slugger",
      "--host",
      "0.0.0.0",
      "--port",
      "19999",
      "--base-url",
      "https://agent.example",
      "--path",
      "agent-a2a",
    ])).toEqual({
      kind: "a2a.serve",
      agent: "slugger",
      host: "0.0.0.0",
      port: 19999,
      baseUrl: "https://agent.example",
      path: "agent-a2a",
    })
    expect(parseOuroCommand(["connect", "agent2agent", "--agent", "slugger"])).toEqual({
      kind: "connect",
      target: "a2a",
      agent: "slugger",
    })
    expect(parseOuroCommand(["a2a", "card"])).toEqual({ kind: "a2a.card" })
    expect(parseOuroCommand(["a2a", "onboard", "--card-url", "https://peer.example/card"])).toEqual({
      kind: "a2a.onboard",
      cardUrl: "https://peer.example/card",
    })
    expect(parseOuroCommand(["a2a", "serve"])).toEqual({ kind: "a2a.serve" })
  })

  it("rejects invalid A2A command shapes", () => {
    expect(() => parseOuroCommand(["a2a", "card", "--wat"])).toThrow(/Usage/)
    expect(() => parseOuroCommand(["a2a", "onboard"])).toThrow(/Usage/)
    expect(() => parseOuroCommand(["a2a", "onboard", "--card-url", "https://peer.example/card", "--trust", "cousin"])).toThrow(/Usage/)
    expect(() => parseOuroCommand(["a2a", "onboard", "--card-url", "https://peer.example/card", "--wat"])).toThrow(/Usage/)
    expect(() => parseOuroCommand(["a2a", "serve", "--port", "70000"])).toThrow("A2A port")
    expect(() => parseOuroCommand(["a2a", "serve", "--wat"])).toThrow(/Usage/)
    expect(() => parseOuroCommand(["a2a", "nope"])).toThrow(/Usage/)
  })
})

describe("ouro A2A CLI execution", () => {
  it.each([false, true])("prints a real v1 agent's A2A card (JSON: %s)", async (json) => {
    const bundlesRoot = mkdtempSync(join(tmpdir(), "ouro-a2a-card-"))
    try {
      const agentRoot = join(bundlesRoot, "slugger.ouro")
      mkdirSync(agentRoot)
      writeFileSync(join(agentRoot, "agent.json"), JSON.stringify({ version: 1, enabled: true }))
      const stdout: string[] = []
      const flags = json ? ["--base-url", "https://agent.example", "--json"] : []
      const result = await runOuroCli(["a2a", "card", "--agent", "slugger", ...flags], createMockDeps({
        bundlesRoot,
        writeStdout: (value) => { stdout.push(value) },
      }))
      if (json) {
        expect(JSON.parse(result).supportedInterfaces[0].url).toBe("https://agent.example/a2a")
      } else {
        expect(result).toContain("A2A agent card for slugger")
        expect(result).toContain("card URL: http://127.0.0.1:")
        expect(result).toContain("endpoint: http://127.0.0.1:")
      }
      expect(stdout[0]).toBe(result)
    } finally {
      rmSync(bundlesRoot, { recursive: true, force: true })
    }
  })

    it("connects A2A onboarding and enables the sense in agent.json", async () => {
    const bundlesRoot = mkdtempSync(join(tmpdir(), "ouro-a2a-connect-"))
    try {
      const agentRoot = join(bundlesRoot, "slugger.ouro")
      const { mkdirSync, writeFileSync, readFileSync } = await import("node:fs")
      mkdirSync(agentRoot, { recursive: true })
      writeFileSync(join(agentRoot, "agent.json"), JSON.stringify({
        version: 1,
        enabled: true,
        provider: "anthropic",
        senses: { cli: { enabled: true }, a2a: { enabled: false }, workbench: { enabled: false } },
        phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
      }), "utf-8")
      const stdout: string[] = []
      const result = await runOuroCli(["connect", "a2a", "--agent", "slugger"], createMockDeps({
        bundlesRoot,
        writeStdout: (value) => { stdout.push(value) },
      }))
      expect(result).toContain("A2A connected for slugger")
      expect(result).toContain("ouro a2a onboard")
      const saved = JSON.parse(readFileSync(join(agentRoot, "agent.json"), "utf-8"))
      expect(saved.senses.a2a.enabled).toBe(true)
      expect(stdout[0]).toBe(result)
    } finally {
      rmSync(bundlesRoot, { recursive: true, force: true })
    }
    })

    it("reports bundle sync from A2A onboarding when the bundle is sync-enabled", async () => {
      const bundlesRoot = mkdtempSync(join(tmpdir(), "ouro-a2a-connect-sync-"))
      try {
        const agentRoot = join(bundlesRoot, "slugger.ouro")
        const { mkdirSync, writeFileSync } = await import("node:fs")
        mkdirSync(agentRoot, { recursive: true })
        writeFileSync(join(agentRoot, "agent.json"), JSON.stringify({
          version: 1,
          enabled: true,
          provider: "anthropic",
          sync: { enabled: true, remote: "origin" },
          senses: { cli: { enabled: true }, a2a: { enabled: false }, workbench: { enabled: false } },
          phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
        }), "utf-8")
        const result = await runOuroCli(["connect", "a2a", "--agent", "slugger"], createMockDeps({ bundlesRoot }))
        expect(result).toContain("A2A connected for slugger")
        expect(result).toContain("bundle sync: could not push bundle changes")
      } finally {
        rmSync(bundlesRoot, { recursive: true, force: true })
      }
    })

    it("onboards an A2A peer through the friend store", async () => {
    const bundlesRoot = mkdtempSync(join(tmpdir(), "ouro-a2a-cli-"))
    mkdirSync(join(bundlesRoot, "slugger.ouro"))
    writeFileSync(join(bundlesRoot, "slugger.ouro", "agent.json"), "{}")
    const card = buildA2AAgentCard({ agentName: "remote", baseUrl: "https://remote.example" })
    try {
      const result = await runOuroCli(["a2a", "onboard", "--agent", "slugger", "--card-url", "https://remote.example/.well-known/agent-card.json", "--trust", "friend"], createMockDeps({
        bundlesRoot,
        fetchImpl: async () => new Response(JSON.stringify(card), {
          status: 200,
          headers: { "content-type": "application/json" },
        }) as Response,
      }))
      expect(result).toContain("onboarded A2A peer: remote")
      expect(result).toContain("trust: friend")
      expect(result).toContain("endpoint: https://remote.example/a2a")
    } finally {
      rmSync(bundlesRoot, { recursive: true, force: true })
    }
  })

  it("onboards an A2A peer with an explicit display name and default trust", async () => {
    const bundlesRoot = mkdtempSync(join(tmpdir(), "ouro-a2a-cli-name-"))
    mkdirSync(join(bundlesRoot, "slugger.ouro"))
    writeFileSync(join(bundlesRoot, "slugger.ouro", "agent.json"), "{}")
    const card = buildA2AAgentCard({ agentName: "remote", baseUrl: "https://remote.example" })
    try {
      const result = await runOuroCli([
        "a2a",
        "onboard",
        "--agent",
        "slugger",
        "--card-url",
        "https://remote.example/.well-known/agent-card.json",
        "--name",
        "Display Remote",
      ], createMockDeps({
        bundlesRoot,
        fetchImpl: async () => new Response(JSON.stringify(card), {
          status: 200,
          headers: { "content-type": "application/json" },
        }) as Response,
      }))
      expect(result).toContain("onboarded A2A peer: Display Remote")
      // @ouro.bot/friends alpha.7 hardened cold contact: a brand-new peer onboarded
      // with no explicit --trust now lands at `stranger` (safe-by-default), not
      // `acquaintance`. The owner raises trust explicitly via --trust or connect_to.
      expect(result).toContain("trust: stranger")
    } finally {
      rmSync(bundlesRoot, { recursive: true, force: true })
    }
  })
})

describe("ouro A2A client commands (identity + sealed message)", () => {
  it("parses identity and message commands", () => {
    expect(parseOuroCommand(["a2a", "identity"])).toEqual({ kind: "a2a.identity" })
    expect(parseOuroCommand(["a2a", "identity", "--identity-file", "/k.json", "--json"])).toEqual({ kind: "a2a.identity", identityFile: "/k.json", json: true })
    expect(parseOuroCommand(["a2a", "message", "--to", "https://a/card", "--text", "hi"])).toEqual({ kind: "a2a.message", to: "https://a/card", text: "hi" })
    expect(parseOuroCommand(["a2a", "message", "--to", "https://a/card", "--text", "hi", "--context", "c1", "--identity-file", "/k.json", "--json"]))
      .toEqual({ kind: "a2a.message", to: "https://a/card", text: "hi", conversationId: "c1", identityFile: "/k.json", json: true })
    expect(parseOuroCommand(["a2a", "message", "--to", "https://a/card", "--delegated", "--text", "books on"]))
      .toEqual({ kind: "a2a.message", to: "https://a/card", text: "books on", delegated: true })
  })

  it("rejects invalid client command shapes", () => {
    expect(() => parseOuroCommand(["a2a", "identity", "--wat"])).toThrow(/Usage: ouro a2a identity/)
    expect(() => parseOuroCommand(["a2a", "message", "--text", "hi"])).toThrow(/Usage: ouro a2a message/)
    expect(() => parseOuroCommand(["a2a", "message", "--to", "https://a/card"])).toThrow(/Usage: ouro a2a message/)
    expect(() => parseOuroCommand(["a2a", "message", "--to", "https://a/card", "--text", "hi", "--wat"])).toThrow(/Usage: ouro a2a message/)
  })

  it("shows an agent's own DID, and copies its key for v2 only when asked", async () => {
    const identity = await import("../../../a2a/identity")
    const self = { did: "did:key:zAgent", seed: "never-printed" } as Awaited<ReturnType<typeof identity.loadSelfA2AIdentity>>
    const load = vi.spyOn(identity, "loadSelfA2AIdentity").mockResolvedValue(self)
    const copy = vi.spyOn(identity, "copyA2AIdentityForV2").mockResolvedValue("macos-keychain (service bot.ouro.a2a, account slugger)")
    try {
      expect(await runOuroCli(["a2a", "identity", "--agent", "slugger"], createMockDeps())).toBe("did: did:key:zAgent\nkey: slugger's vault")
      expect(JSON.parse(await runOuroCli(["a2a", "identity", "--agent", "slugger", "--json"], createMockDeps()))).toEqual({ did: "did:key:zAgent", agent: "slugger", keptIn: "agent vault" })
      expect(copy).not.toHaveBeenCalled()
      expect(await runOuroCli(["a2a", "identity", "--agent", "slugger", "--copy-for-v2"], createMockDeps())).toContain("copied for v2 to: macos-keychain (service bot.ouro.a2a, account slugger)")
      expect(JSON.parse(await runOuroCli(["a2a", "identity", "--agent", "slugger", "--copy-for-v2", "--json"], createMockDeps())).copiedTo).toContain("account slugger")
      expect(load).toHaveBeenCalledWith({ agentName: "slugger" })
    } finally { load.mockRestore(); copy.mockRestore() }
    expect(() => parseOuroCommand(["a2a", "identity", "--copy-for-v2"])).toThrow(/Usage: ouro a2a identity/)
    expect(() => parseOuroCommand(["a2a", "identity", "--agent", "slugger", "--identity-file", "/x"])).toThrow(/Usage: ouro a2a identity/)
  })

  it("changes an agent's own key and says what still has to happen", async () => {
    const identity = await import("../../../a2a/identity")
    const change = vi.spyOn(identity, "changeSelfA2AKey").mockResolvedValue({ oldDid: "did:key:zOld", newDid: "did:key:zNew" })
    try {
      const text = await runOuroCli(["a2a", "identity", "--agent", "slugger", "--change-key"], createMockDeps())
      expect(text).toContain("old did: did:key:zOld\nnew did: did:key:zNew\nRestart the daemon to use the new key (`ouro stop && ouro up`)")
      expect(JSON.parse(await runOuroCli(["a2a", "identity", "--agent", "slugger", "--change-key", "--json"], createMockDeps()))).toMatchObject({ agent: "slugger", oldDid: "did:key:zOld", newDid: "did:key:zNew" })
      expect(change).toHaveBeenCalledWith({ agentName: "slugger" })
    } finally { change.mockRestore() }
    expect(() => parseOuroCommand(["a2a", "identity", "--change-key"])).toThrow(/Usage: ouro a2a identity/)
    expect(() => parseOuroCommand(["a2a", "identity", "--agent", "slugger", "--change-key", "--copy-for-v2"])).toThrow(/Usage: ouro a2a identity/)
  })

  it("prints the client identity DID, minting the key file once", async () => {
    const dir = mkdtempSync(join(tmpdir(), "ouro-a2a-id-"))
    try {
      const identityFile = join(dir, "client.json")
      const text = await runOuroCli(["a2a", "identity", "--identity-file", identityFile], createMockDeps())
      expect(text).toMatch(/^did: did:key:z\S+\nidentity file: .*\nkey: macos-keychain \(service bot\.ouro\.a2a, account /)
      const json = JSON.parse(await runOuroCli(["a2a", "identity", "--identity-file", identityFile, "--json"], createMockDeps()))
      expect(text).toContain(json.did)
      expect(json.identityFile).toBe(identityFile)
      expect(text).toContain(`key: ${json.keptIn}`)
    } finally {
      rmSync(dir, { recursive: true, force: true })
    }
  })

  it("chats with a trusting agent over sealed A2A", async () => {
    const { ready, didKeyIdentityFromEd25519 } = await import("@ouro.bot/friends/a2a-client")
    const { FileFriendStore, upsertAgentPeer } = await import("@ouro.bot/friends")
    const { startA2AServer } = await import("../../../a2a/server")
    const { loadOrMintA2AIdentityFile } = await import("../../../a2a/identity")
    const sodium = await ready()
    const dir = mkdtempSync(join(tmpdir(), "ouro-a2a-chat-"))
    const agentRoot = join(dir, "agent.ouro")
    const identityFile = join(dir, "client.json")
    const kp = sodium.crypto_sign_keypair()
    const agent = { ...didKeyIdentityFromEd25519({ sodium, ed25519Pub: kp.publicKey, ed25519Priv: kp.privateKey }), seed: "unused" }
    const client = await loadOrMintA2AIdentityFile({ filePath: identityFile, sodium })
    const store = new FileFriendStore(join(agentRoot, "friends"))
    const clientPeer = await upsertAgentPeer(store, { name: "Client", agentId: client.did, trustLevel: "family", a2a: { did: client.did, agentId: client.did, endpointUrl: "https://client.example/a2a" } })
    await store.put(clientPeer.id, { ...clientPeer, admissionState: "active" })
    const server = await startA2AServer({ agentName: "chatty", agentRoot, port: 0, identity: agent, turnRunner: async ({ message }) => ({ response: `pong:${message}` }) })
    try {
      const cardUrl = new URL("/.well-known/agent-card.json", server.url).toString()
      const text = await runOuroCli(["a2a", "message", "--to", cardUrl, "--text", "ping", "--context", "c-9", "--identity-file", identityFile], createMockDeps({ fetchImpl: fetch }))
      expect(text).toBe("chatty: pong:ping\n[conversation: c-9]")
      const json = JSON.parse(await runOuroCli(["a2a", "message", "--to", cardUrl, "--text", "again", "--identity-file", identityFile, "--json"], createMockDeps({ fetchImpl: fetch })))
      expect(json.text).toBe("pong:again")
      expect(json.peerDid).toBe(agent.did)
      // --delegated signs the principal marker; this agent has no delegation, so it refuses.
      await expect(runOuroCli(["a2a", "message", "--to", cardUrl, "--text", "books on", "--delegated", "--identity-file", identityFile], createMockDeps({ fetchImpl: fetch })))
        .rejects.toThrow("delegated command refused: not_enabled")
      // With --json a refusal is a result on stdout, not a stack trace, and the exit code is 1.
      const setExitCode = vi.fn()
      const writeStdout = vi.fn()
      const refused = JSON.parse(await runOuroCli(["a2a", "message", "--to", cardUrl, "--text", "books on", "--delegated", "--identity-file", identityFile, "--json"], createMockDeps({ fetchImpl: fetch, setExitCode, writeStdout })))
      expect(refused).toMatchObject({ ok: false, reason: "not_enabled", nothingRan: true })
      expect(typeof refused.message).toBe("string")
      expect(typeof refused.next).toBe("string")
      expect(setExitCode).toHaveBeenCalledWith(1)
      expect(writeStdout).toHaveBeenCalledTimes(1)
      // Anything that is not a refusal still throws, even with --json.
      await expect(runOuroCli(["a2a", "message", "--to", "http://127.0.0.1:9/.well-known/agent-card.json", "--text", "x", "--identity-file", identityFile, "--json"], createMockDeps({ fetchImpl: fetch }))).rejects.toThrow()
    } finally {
      await server.close()
      rmSync(dir, { recursive: true, force: true })
    }
  })

  it("says a delegated command may already have run when the CLI refuses the peer's reply", async () => {
    const { ready, didKeyIdentityFromEd25519 } = await import("@ouro.bot/friends/a2a-client")
    const { sealChatMessage } = await import("../../../a2a/sealed-chat")
    const { loadOrMintA2AIdentityFile } = await import("../../../a2a/identity")
    const sodium = await ready()
    const dir = mkdtempSync(join(tmpdir(), "ouro-a2a-reply-refused-"))
    const identityFile = join(dir, "client.json")
    try {
      const client = await loadOrMintA2AIdentityFile({ filePath: identityFile, sodium })
      const mint = () => { const kp = sodium.crypto_sign_keypair(); return didKeyIdentityFromEd25519({ sodium, ed25519Pub: kp.publicKey, ed25519Priv: kp.privateKey }) }
      const agent = mint()
      // The peer ran the command, but its reply does not open here (here: sealed by a key the card does not name).
      const reply = sealChatMessage({ sodium, from: mint(), recipientDid: client.did, recipientEd25519Pub: client.ed25519Pub, text: "done" })
      const card = { name: "Agent", url: "https://agent.example/a2a", preferredTransport: "JSONRPC", did: agent.did }
      const rpc = { jsonrpc: "2.0", id: "1", result: { id: "t", status: { message: { role: "ROLE_AGENT", parts: reply.parts } } } }
      const fetchImpl: typeof fetch = async (_input, init) => Response.json(init?.method === "POST" ? { ...rpc, id: JSON.parse(String(init.body)).id } : card)
      await expect(runOuroCli(["a2a", "message", "--to", "https://agent.example/card", "--text", "books on", "--delegated", "--identity-file", identityFile], createMockDeps({ fetchImpl })))
        .rejects.toThrow("A2A chat reply rejected: resolve_failed; the call may already have run on the peer")
    } finally {
      rmSync(dir, { recursive: true, force: true })
    }
  })

  it("says delivered, and exits 0, when the peer takes the message and answers later", async () => {
    const { ready, didKeyIdentityFromEd25519 } = await import("@ouro.bot/friends/a2a-client")
    const sodium = await ready()
    const dir = mkdtempSync(join(tmpdir(), "ouro-a2a-submitted-"))
    try {
      const kp = sodium.crypto_sign_keypair()
      const agent = didKeyIdentityFromEd25519({ sodium, ed25519Pub: kp.publicKey, ed25519Priv: kp.privateKey })
      const card = { name: "slugger", url: "https://agent.example/a2a", preferredTransport: "JSONRPC", did: agent.did }
      const rpc = { jsonrpc: "2.0", id: "1", result: { id: "task-7", status: { state: "TASK_STATE_SUBMITTED" } } }
      const fetchImpl: typeof fetch = async (_input, init) => Response.json(init?.method === "POST" ? { ...rpc, id: JSON.parse(String(init.body)).id } : card)
      const identityFile = join(dir, "client.json")
      const setExitCode = vi.fn()
      const text = await runOuroCli(["a2a", "message", "--to", "https://agent.example/card", "--text", "page", "--context", "c-3", "--identity-file", identityFile], createMockDeps({ fetchImpl, setExitCode }))
      expect(text).toBe("slugger: delivered (reply comes later)\n[conversation: c-3]")
      const json = JSON.parse(await runOuroCli(["a2a", "message", "--to", "https://agent.example/card", "--text", "page", "--identity-file", identityFile, "--json"], createMockDeps({ fetchImpl, setExitCode })))
      expect(json).toMatchObject({ replyLater: true, taskId: "task-7", peerDid: agent.did, peerName: "slugger" })
      expect(json.text).toBeUndefined()
      expect(setExitCode).not.toHaveBeenCalled()
    } finally {
      rmSync(dir, { recursive: true, force: true })
    }
  })
})
