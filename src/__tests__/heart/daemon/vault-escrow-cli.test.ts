import * as crypto from "node:crypto"
import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest"
import { ed25519PubToDidKey, ready, type Sodium } from "@ouro.bot/friends/a2a-client"
import { emitNervesEvent } from "../../../nerves/runtime"

const vaultFakes = vi.hoisted(() => ({
  // Unlock secrets "stored on this machine", keyed by agent; the fake never touches a real keychain or file store.
  stored: new Map<string, { secret: string; location: string }>(),
  storeLocation: "macOS Keychain",
  probe: vi.fn(async (_agent: string, _secret: string) => undefined),
  createVaultAccount: vi.fn(async () => ({ success: true })),
}))

vi.mock("../../../repertoire/vault-unlock", async () => {
  const actual = await vi.importActual<typeof import("../../../repertoire/vault-unlock")>("../../../repertoire/vault-unlock")
  return {
    ...actual,
    storeVaultUnlockSecret: vi.fn((config: { agentName: string }, secret: string) => {
      vaultFakes.stored.set(config.agentName, { secret, location: vaultFakes.storeLocation })
      return { kind: "macos-keychain", secure: true, location: "macOS Keychain" }
    }),
    resolveVaultUnlockStore: vi.fn(() => ({ kind: "macos-keychain", secure: true, location: "macOS Keychain" })),
    readVaultUnlockSecret: vi.fn((config: { agentName: string }) => {
      const found = vaultFakes.stored.get(config.agentName)
      if (!found) throw new Error(`Ouro credential vault is locked on this machine for ${config.agentName}.`)
      return { secret: found.secret, store: { kind: "macos-keychain", secure: true, location: found.location }, source: {} }
    }),
  }
})

vi.mock("../../../repertoire/vault-setup", () => ({
  createVaultAccount: (...args: unknown[]) => vaultFakes.createVaultAccount(...(args as [])),
}))

vi.mock("../../../repertoire/credential-access", () => ({
  resetCredentialStore: () => undefined,
  probeCredentialVaultAccess: (agent: string, secret: string) => vaultFakes.probe(agent, secret),
  getCredentialStore: () => ({
    get: async () => null,
    getRawSecret: async () => { throw new Error("no credential") },
    store: async () => undefined,
    list: async () => [],
    delete: async () => false,
    isReady: () => true,
  }),
}))

import { parseOuroCommand, runOuroCli, type OuroCliDeps } from "../../../heart/daemon/daemon-cli"
import { resealEscrowAfterUnlockChange } from "../../../heart/daemon/vault-escrow-command"
import { escrowPath, heldPath, parseEscrowBlob, parseHeldBlob } from "../../../repertoire/vault-escrow"

const SECRET = "Correct-horse-battery-1!"
let sodium: Sodium
const cleanup: string[] = []

beforeAll(async () => {
  sodium = await ready()
})

beforeEach(() => {
  vaultFakes.stored.clear()
  vaultFakes.storeLocation = "macOS Keychain"
  vaultFakes.probe.mockClear()
})

afterEach(() => {
  for (const dir of cleanup.splice(0)) fs.rmSync(dir, { recursive: true, force: true })
})

function emitTestEvent(name: string): void {
  emitNervesEvent({ component: "daemon", event: "daemon.test_run", message: name, meta: { test: true } })
}

function newSeed(): string {
  return crypto.randomBytes(32).toString("base64url")
}

function didOf(seed: string): string {
  return ed25519PubToDidKey(sodium.crypto_sign_seed_keypair(new Uint8Array(Buffer.from(seed, "base64url"))).publicKey)
}

function world() {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "vault-escrow-cli-"))
  cleanup.push(root)
  const bundlesRoot = path.join(root, "bundles")
  const homeDir = path.join(root, "home")
  fs.mkdirSync(homeDir, { recursive: true })
  const seeds = new Map<string, string>()
  const output: string[] = []
  let exitCode = 0
  const bundle = (agent: string) => path.join(bundlesRoot, `${agent}.ouro`)
  const writeConfig = (agent: string, vault: Record<string, unknown>) => {
    fs.mkdirSync(bundle(agent), { recursive: true })
    fs.writeFileSync(path.join(bundle(agent), "agent.json"), JSON.stringify({
      version: 2,
      enabled: true,
      humanFacing: { provider: "anthropic", model: "claude-opus-4-6" },
      agentFacing: { provider: "anthropic", model: "claude-opus-4-6" },
      vault,
    }, null, 2))
  }
  const publish = (agent: string, seed: string) => {
    seeds.set(agent, seed)
    fs.mkdirSync(path.join(bundle(agent), "a2a"), { recursive: true })
    fs.writeFileSync(path.join(bundle(agent), "a2a", "public-identity.json"), JSON.stringify({ did: didOf(seed) }))
    return didOf(seed)
  }
  const deps = (overrides: Partial<OuroCliDeps> = {}): OuroCliDeps => ({
    socketPath: "/tmp/test-socket",
    sendCommand: async () => ({ ok: true, summary: "" }),
    startDaemonProcess: async () => ({ pid: null }),
    writeStdout: (text: string) => output.push(text),
    checkSocketAlive: async () => false,
    cleanupStaleSocket: () => {},
    fallbackPendingMessage: () => "",
    setExitCode: (code: number) => { exitCode = code },
    bundlesRoot,
    homeDir,
    vaultEscrow: {
      sodium,
      seedSources: (agent: string) => [{ describe: `the fake key for ${agent}`, read: () => seeds.get(agent) ?? null }],
      now: () => new Date("2026-12-22T10:00:00.000Z"),
    },
    ...overrides,
  } as OuroCliDeps)
  return { bundlesRoot, homeDir, bundle, writeConfig, publish, deps, output, exitCode: () => exitCode, read: (agent: string, rel: string) => fs.readFileSync(path.join(bundle(agent), rel), "utf8") }
}

const BUDDY = (agent: string) => ({ email: `${agent}@ouro.bot`, serverUrl: "https://vault.ouro.bot", escrow: { holders: [{ agent }] } })

describe("ouro vault escrow", () => {
  it("parses escrow and unlock --from-escrow, and refuses two secret sources", () => {
    emitTestEvent("vault escrow parse")
    expect(parseOuroCommand(["vault", "escrow", "--agent", "slugger", "--json"])).toEqual({ kind: "vault.escrow", agent: "slugger", json: true })
    expect(parseOuroCommand(["vault", "escrow"])).toEqual({ kind: "vault.escrow" })
    expect(() => parseOuroCommand(["vault", "escrow", "--agent", "slugger", "--loud"])).toThrow("Usage: ouro vault escrow [--agent <name>] [--json]")
    expect(parseOuroCommand(["vault", "unlock", "--agent", "slugger", "--from-escrow", "ouroboros"])).toEqual({ kind: "vault.unlock", agent: "slugger", fromEscrow: "ouroboros" })
    expect(() => parseOuroCommand(["vault", "unlock", "--from-escrow"])).toThrow("--from-escrow <buddy>")
    expect(() => parseOuroCommand(["vault", "unlock", "--from-escrow", "--agent"])).toThrow("--from-escrow <buddy>")
    expect(() => parseOuroCommand(["vault", "unlock", "--from-escrow", "a", "--from-escrow", "b"])).toThrow("--from-escrow <buddy>")
    expect(() => parseOuroCommand(["vault", "unlock", "--from-escrow", "a", "--secret-file", "/x"])).toThrow("takes --from-escrow or --secret-file, not both")
    expect(() => parseOuroCommand(["vault", "status", "--from-escrow", "a"])).toThrow()
  })

  it("seals to the buddy, holds the buddy's copy, says what it did, and answers in JSON", async () => {
    emitTestEvent("vault escrow both sides")
    const w = world()
    w.writeConfig("slugger", BUDDY("ouroboros"))
    w.writeConfig("ouroboros", BUDDY("slugger"))
    const ouroDid = w.publish("ouroboros", newSeed())
    w.publish("slugger", newSeed())
    vaultFakes.stored.set("slugger", { secret: SECRET, location: "macOS Keychain" })

    const text = await runOuroCli(["vault", "escrow", "--agent", "slugger"], w.deps())
    expect(text).toContain("vault escrow for slugger\nouroboros:\n  your copy: sealed")
    expect(text).toContain(ouroDid)
    expect(text).toContain("ouroboros has it: ouroboros hasn't picked up your new copy yet")
    expect(text).toContain("secret values were not printed")
    expect(text).not.toContain(SECRET)
    expect(w.exitCode()).toBe(0)

    // ouroboros's own secret isn't on this machine: its seal fails, but it still holds slugger's copy, and the run fails.
    const json = JSON.parse(await runOuroCli(["vault", "escrow", "--agent", "ouroboros", "--json"], w.deps())) as { ok: boolean; buddies: Array<{ hold: { status: string } }> }
    expect(json.ok).toBe(false)
    expect(json.buddies[0]!.hold.status).toBe("held")
    expect(w.exitCode()).toBe(1)
    expect(parseHeldBlob(w.read("ouroboros", heldPath("slugger")))!.owner).toBe("slugger")
  })

  it("refuses with the exact config to add when no buddy is configured", async () => {
    emitTestEvent("vault escrow not configured")
    const w = world()
    w.writeConfig("slugger", { email: "slugger@ouro.bot", serverUrl: "https://vault.ouro.bot" })
    await expect(runOuroCli(["vault", "escrow", "--agent", "slugger"], w.deps())).rejects.toThrow('"escrow": { "holders"')
  })

  it("re-key end to end: the buddy re-seals to the new DID, unlock --from-escrow verifies, stores and re-seals", async () => {
    emitTestEvent("vault escrow re-key end to end")
    const w = world()
    w.writeConfig("slugger", BUDDY("ouroboros"))
    w.writeConfig("ouroboros", BUDDY("slugger"))
    const ouroDid = w.publish("ouroboros", newSeed())
    w.publish("slugger", newSeed())
    vaultFakes.stored.set("slugger", { secret: SECRET, location: "macOS Keychain" })
    await runOuroCli(["vault", "escrow", "--agent", "slugger"], w.deps())
    await runOuroCli(["vault", "escrow", "--agent", "ouroboros"], w.deps())

    // The reboot: slugger's keychain and A2A key are gone; it mints a new key and publishes the new DID.
    vaultFakes.stored.clear()
    const newDid = w.publish("slugger", newSeed())
    await expect(runOuroCli(["vault", "unlock", "--agent", "slugger", "--from-escrow", "ouroboros"], w.deps()))
      .rejects.toThrow("ouroboros must run `ouro vault escrow --agent ouroboros`")
    expect(vaultFakes.probe).not.toHaveBeenCalled()

    await runOuroCli(["vault", "escrow", "--agent", "ouroboros"], w.deps())
    expect(parseHeldBlob(w.read("ouroboros", heldPath("slugger")))!.ownerDid).toBe(newDid)

    const later = new Date("2026-12-23T10:00:00.000Z")
    const restored = await runOuroCli(["vault", "unlock", "--agent", "slugger", "--from-escrow", "ouroboros"], w.deps({
      vaultEscrow: { ...w.deps().vaultEscrow!, now: () => later },
    }))
    expect(vaultFakes.probe).toHaveBeenCalledWith("slugger", SECRET)
    expect(vaultFakes.stored.get("slugger")!.secret).toBe(SECRET)
    expect(restored).toContain("vault unlocked for slugger")
    expect(restored).toContain("unlock secret taken back from the copy ouroboros holds")
    expect(restored).toContain("escrow: sealed your new vault unlock secret to ouroboros")
    expect(restored).not.toContain(SECRET)
    const blob = parseEscrowBlob(w.read("slugger", escrowPath("ouroboros")))!
    expect(blob).toMatchObject({ holderDid: ouroDid, sealedAt: later.toISOString() })
  })

  it("does not store a secret from escrow that fails the vault check", async () => {
    emitTestEvent("vault escrow unlock verify fails")
    const w = world()
    w.writeConfig("slugger", BUDDY("ouroboros"))
    w.writeConfig("ouroboros", BUDDY("slugger"))
    w.publish("ouroboros", newSeed())
    w.publish("slugger", newSeed())
    vaultFakes.stored.set("slugger", { secret: SECRET, location: "macOS Keychain" })
    await runOuroCli(["vault", "escrow", "--agent", "slugger"], w.deps())
    await runOuroCli(["vault", "escrow", "--agent", "ouroboros"], w.deps())
    vaultFakes.stored.clear()
    vaultFakes.probe.mockRejectedValueOnce(new Error("bw CLI rejected the saved vault unlock secret"))
    await expect(runOuroCli(["vault", "unlock", "--agent", "slugger", "--from-escrow", "ouroboros"], w.deps())).rejects.toThrow("bw CLI rejected")
    expect(vaultFakes.stored.has("slugger")).toBe(false)
  })

  it("re-seals after create, replace and recover, keeps the escrow config, and never fails them", async () => {
    emitTestEvent("vault escrow after create replace recover")
    const w = world()
    w.writeConfig("slugger", BUDDY("ouroboros"))
    w.publish("slugger", newSeed())
    // ouroboros hasn't published a DID yet: the re-seal can't run, and says so.
    const promptSecret = async () => "Chosen-new-secret1!"
    const created = await runOuroCli(["vault", "create", "--agent", "slugger", "--email", "slugger@ouro.bot", "--server", "https://vault.example.com"], w.deps({ promptSecret }))
    expect(created).toContain("vault created for slugger")
    expect(created).toContain("escrow: couldn't refresh the copy for ouroboros (")
    expect(created).toContain("This command itself succeeded; run `ouro vault escrow --agent slugger` once that is fixed.")
    expect(JSON.parse(w.read("slugger", "agent.json")).vault.escrow).toEqual({ holders: [{ agent: "ouroboros" }] })

    w.writeConfig("ouroboros", BUDDY("slugger"))
    w.publish("ouroboros", newSeed())
    const replaced = await runOuroCli(["vault", "replace", "--agent", "slugger"], w.deps({ promptSecret }))
    expect(replaced).toContain("vault replaced for slugger")
    expect(replaced).toContain("escrow: sealed your new vault unlock secret to ouroboros")
    expect(JSON.parse(w.read("slugger", "agent.json")).vault.escrow).toEqual({ holders: [{ agent: "ouroboros" }] })

    const source = path.join(w.homeDir, "export.json")
    fs.writeFileSync(source, "{}")
    const recovered = await runOuroCli(["vault", "recover", "--agent", "slugger", "--from", source], w.deps({ promptSecret }))
    expect(recovered).toContain("vault recovered for slugger")
    expect(recovered).toContain("escrow: sealed your new vault unlock secret to ouroboros")
  })

  it("re-seal after an unlock change stays quiet without buddies, and reports a broken config without throwing", async () => {
    emitTestEvent("vault escrow reseal edges")
    const w = world()
    expect(await resealEscrowAfterUnlockChange("nobody", w.deps())).toBeNull()
    w.writeConfig("slugger", { email: "slugger@ouro.bot", serverUrl: "https://vault.ouro.bot" })
    expect(await resealEscrowAfterUnlockChange("slugger", w.deps())).toBeNull()
    w.writeConfig("slugger", { email: "slugger@ouro.bot", serverUrl: "https://vault.ouro.bot", escrow: { holders: ["ouroboros"] } })
    const line = await resealEscrowAfterUnlockChange("slugger", w.deps())
    expect(line).toContain("escrow: couldn't refresh the buddy copies (")
    expect(line).toContain("run `ouro vault escrow --agent slugger` once that is fixed.")
  })

  it("re-seals when the local file store changed since the last seal, and not otherwise", async () => {
    emitTestEvent("vault escrow file store mtime")
    const w = world()
    w.writeConfig("slugger", BUDDY("ouroboros"))
    w.writeConfig("ouroboros", BUDDY("slugger"))
    w.publish("ouroboros", newSeed())
    w.publish("slugger", newSeed())
    const storeFile = path.join(w.homeDir, "slot.secret")
    fs.writeFileSync(storeFile, "x")
    fs.utimesSync(storeFile, new Date("2026-12-01T00:00:00.000Z"), new Date("2026-12-01T00:00:00.000Z"))
    vaultFakes.stored.set("slugger", { secret: SECRET, location: storeFile })
    expect(await runOuroCli(["vault", "escrow", "--agent", "slugger"], w.deps())).toContain("your copy: sealed")
    expect(await runOuroCli(["vault", "escrow", "--agent", "slugger"], w.deps())).toContain("your copy: already sealed")
    fs.utimesSync(storeFile, new Date("2026-12-30T00:00:00.000Z"), new Date("2026-12-30T00:00:00.000Z"))
    expect(await runOuroCli(["vault", "escrow", "--agent", "slugger"], w.deps())).toContain("your copy: sealed")
  })
})
