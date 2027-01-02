import * as crypto from "node:crypto"
import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { afterEach, beforeAll, describe, expect, it, vi } from "vitest"
import { ed25519PubToDidKey, ready, type Sodium } from "@ouro.bot/friends/a2a-client"
import {
  BundleUnreachableError, createBundleReader, escrowNotConfiguredMessage, escrowPath, heldPath, openHeldCopy, parseEscrowBlob,
  parseHeldBlob, readBundleDid, readEscrowBuddies, resolveOwnEscrowKey, runEscrow, sealForBuddies, v2SeedSource,
  type BundleReader, type EscrowBuddy, type EscrowContext, type OwnerSecret, type RunCommand,
} from "../../repertoire/vault-escrow"

const SECRET = "Correct-Horse-9!"
const ACCOUNT = "https://vault.ouro.bot:slugger@ouro.bot"

let sodium: Sodium
beforeAll(async () => {
  sodium = await ready()
})

const roots: string[] = []
afterEach(() => {
  vi.restoreAllMocks()
  for (const root of roots.splice(0)) fs.rmSync(root, { recursive: true, force: true })
})

function tempDir(name: string): string {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), `${name}-`))
  roots.push(dir)
  return dir
}

function newSeed(): string {
  return crypto.randomBytes(32).toString("base64url")
}

function didOf(seed: string): string {
  return ed25519PubToDidKey(sodium.crypto_sign_seed_keypair(new Uint8Array(Buffer.from(seed, "base64url"))).publicKey)
}

/** Two agents whose bundles sit side by side under one bundles root, read through the real local BundleReader. */
function world() {
  const bundlesRoot = tempDir("escrow-bundles")
  const seeds: Record<string, string> = {}
  const publish = (agent: string, seed: string): string => {
    seeds[agent] = seed
    const key = didOf(seed)
    const file = path.join(bundlesRoot, `${agent}.ouro`, "a2a", "public-identity.json")
    fs.mkdirSync(path.dirname(file), { recursive: true })
    fs.writeFileSync(file, `${JSON.stringify({ did: key })}\n`)
    return key
  }
  const ctx = (me: string, buddies: EscrowBuddy[], overrides: Partial<EscrowContext> = {}): EscrowContext => ({
    me,
    myBundleRoot: path.join(bundlesRoot, `${me}.ouro`),
    buddies,
    reader: createBundleReader({ buddies, bundlesRoot }),
    sodium,
    seedSources: () => [{ describe: "fake v2 key store", read: () => seeds[me] ?? null }],
    now: () => new Date("2026-12-22T10:00:00.000Z"),
    ...overrides,
  })
  const file = (agent: string, rel: string) => path.join(bundlesRoot, `${agent}.ouro`, rel)
  return { bundlesRoot, seeds, publish, ctx, file }
}

const owner: OwnerSecret = { secret: SECRET, account: ACCOUNT }

function forgedOpen(sealed: string, attackerSeed: string): string | null {
  const pair = sodium.crypto_sign_seed_keypair(new Uint8Array(Buffer.from(attackerSeed, "base64url")))
  try {
    return Buffer.from(sodium.crypto_box_seal_open(
      Buffer.from(sealed, "base64"),
      sodium.crypto_sign_ed25519_pk_to_curve25519(pair.publicKey),
      sodium.crypto_sign_ed25519_sk_to_curve25519(pair.privateKey),
    )).toString("utf8")
  } catch {
    return null
  }
}

describe("vault escrow", () => {
  it("seals to the buddy, the buddy holds it for the owner's key, and the owner opens it again", () => {
    const w = world()
    w.publish("slugger", newSeed())
    const ouroDid = w.publish("ouroboros", newSeed())
    const slugger = w.ctx("slugger", [{ agent: "ouroboros" }])
    const { now: _clock, ...ouroboros } = w.ctx("ouroboros", [{ agent: "slugger" }])

    const first = runEscrow(slugger, owner)
    expect(first[0]!.seal).toMatchObject({ ok: true, status: "sealed" })
    expect(first[0]!.seal.message).toContain(ouroDid)
    expect(first[0]!.receipt).toMatchObject({ ok: true, status: "behind" })
    expect(first[0]!.receipt.message).toContain("it picks it up next time it runs `ouro vault escrow --agent ouroboros`")
    expect(first[0]!.hold).toMatchObject({ ok: true, status: "nothing-to-hold" })
    const blob = parseEscrowBlob(fs.readFileSync(w.file("slugger", escrowPath("ouroboros")), "utf8"))!
    expect(blob).toMatchObject({ owner: "slugger", holder: "ouroboros", holderDid: ouroDid, account: ACCOUNT, sealedAt: "2026-12-22T10:00:00.000Z" })
    expect(JSON.stringify(blob)).not.toContain(SECRET)

    const held = runEscrow(ouroboros, new Error("Ouro credential vault is locked on this machine for ouroboros.\nmore"))
    expect(held[0]!.hold).toMatchObject({ ok: true, status: "held" })
    expect(held[0]!.seal).toMatchObject({ ok: false, status: "failed" })
    expect(held[0]!.seal.message).toContain("couldn't read your vault unlock secret on this machine (Ouro credential vault is locked on this machine for ouroboros.)")
    expect(held[0]!.seal.message).toContain("Next: run `ouro vault unlock --agent ouroboros`, then `ouro vault escrow --agent ouroboros`.")
    expect(held[0]!.receipt.status).toBe("skipped")
    expect(fs.readFileSync(w.file("ouroboros", heldPath("slugger")), "utf8")).not.toContain(SECRET)

    expect(runEscrow(slugger, owner)[0]!.receipt).toMatchObject({ status: "current", message: "ouroboros holds your current copy" })
    expect(openHeldCopy(slugger, "ouroboros")).toBe(SECRET)
    expect(sealForBuddies(ouroboros, { ...owner, account: "o" })[0]!.step.status).toBe("sealed")
  })

  it("is idempotent: a second run says already sealed and writes nothing", () => {
    const w = world()
    w.publish("slugger", newSeed())
    w.publish("ouroboros", newSeed())
    const slugger = w.ctx("slugger", [{ agent: "ouroboros" }])
    const ouroboros = w.ctx("ouroboros", [{ agent: "slugger" }])
    runEscrow(slugger, owner)
    runEscrow(ouroboros, { ...owner, account: "x" })
    const before = [w.file("slugger", escrowPath("ouroboros")), w.file("ouroboros", heldPath("slugger"))].map((file) => fs.readFileSync(file, "utf8"))
    const later = { ...slugger, now: () => new Date("2026-12-23T00:00:00.000Z") }
    const again = runEscrow(later, { ...owner, changedAt: new Date("2026-12-01T00:00:00.000Z") })
    expect(again[0]!.seal).toMatchObject({ ok: true, status: "already-sealed" })
    expect(again[0]!.seal.message).toContain("already sealed to ouroboros's key")
    expect(runEscrow({ ...ouroboros, now: later.now }, { ...owner, account: "x" })[0]!.hold).toMatchObject({ ok: true, status: "already-held" })
    const after = [w.file("slugger", escrowPath("ouroboros")), w.file("ouroboros", heldPath("slugger"))].map((file) => fs.readFileSync(file, "utf8"))
    expect(after).toEqual(before)
  })

  it("re-seals when the local unlock store changed after the last seal, or when forced", () => {
    const w = world()
    w.publish("slugger", newSeed())
    w.publish("ouroboros", newSeed())
    const slugger = w.ctx("slugger", [{ agent: "ouroboros" }])
    runEscrow(slugger, owner)
    const later = { ...slugger, now: () => new Date("2026-12-24T00:00:00.000Z") }
    expect(runEscrow(later, { ...owner, changedAt: new Date("2026-12-23T00:00:00.000Z") })[0]!.seal.status).toBe("sealed")
    const forced = sealForBuddies({ ...slugger, now: () => new Date("2026-12-25T00:00:00.000Z") }, owner, { force: true })
    expect(forced).toEqual([{ buddy: "ouroboros", step: expect.objectContaining({ ok: true, status: "sealed" }) }])
    expect(sealForBuddies(slugger, owner)[0]!.step.status).toBe("already-sealed")
    expect(parseEscrowBlob(fs.readFileSync(w.file("slugger", escrowPath("ouroboros")), "utf8"))!.sealedAt).toBe("2026-12-25T00:00:00.000Z")
  })

  it("re-key flow: the holder re-seals to the owner's new DID, and the owner opens it with the new seed", () => {
    const w = world()
    const oldDid = w.publish("slugger", newSeed())
    w.publish("ouroboros", newSeed())
    const slugger = w.ctx("slugger", [{ agent: "ouroboros" }])
    const ouroboros = w.ctx("ouroboros", [{ agent: "slugger" }])
    runEscrow(slugger, owner)
    runEscrow(ouroboros, owner)

    // The keychain is lost: slugger's daemon mints a new key and publishes its DID.
    const newDid = w.publish("slugger", newSeed())
    expect(newDid).not.toBe(oldDid)
    expect(() => openHeldCopy(slugger, "ouroboros")).toThrow(
      `can't restore slugger's vault unlock from ouroboros: the copy ouroboros holds is sealed to ${oldDid}, not to your current key ${newDid}. Next: ouroboros must run \`ouro vault escrow --agent ouroboros\` now that your DID is published, then run \`ouro vault unlock --agent slugger --from-escrow ouroboros\`.`,
    )

    const rekeyed = runEscrow(ouroboros, owner)
    expect(rekeyed[0]!.hold).toMatchObject({ ok: true, status: "held" })
    expect(parseHeldBlob(fs.readFileSync(w.file("ouroboros", heldPath("slugger")), "utf8"))!.ownerDid).toBe(newDid)
    expect(openHeldCopy(slugger, "ouroboros")).toBe(SECRET)
  })

  it("holder DID mismatch refuses: a copy sealed to a key the holder no longer has", () => {
    const w = world()
    w.publish("slugger", newSeed())
    w.publish("ouroboros", newSeed())
    const slugger = w.ctx("slugger", [{ agent: "ouroboros" }])
    const ouroboros = w.ctx("ouroboros", [{ agent: "slugger" }])
    runEscrow(slugger, owner)
    const ouroNew = w.publish("ouroboros", newSeed())
    const refused = runEscrow(ouroboros, owner)[0]!.hold
    expect(refused.ok).toBe(false)
    expect(refused.message).toContain(`slugger's copy is sealed to a key I no longer have`)
    expect(refused.message).toContain(`mine is now ${ouroNew}`)
    expect(refused.message).toContain("You hold no copy for slugger yet")
    expect(refused.message).toContain("Next: ask slugger to run `ouro vault escrow --agent slugger`.")
    expect(fs.existsSync(w.file("ouroboros", heldPath("slugger")))).toBe(false)

    expect(runEscrow(slugger, owner)[0]!.seal.message).toContain("(ouroboros's key changed)")
    expect(runEscrow(ouroboros, owner)[0]!.hold.status).toBe("held")
  })

  it("refuses with no fallback when the buddy's public-identity.json is missing or malformed", () => {
    const w = world()
    w.publish("slugger", newSeed())
    fs.mkdirSync(path.join(w.bundlesRoot, "ouroboros.ouro"), { recursive: true })
    const slugger = w.ctx("slugger", [{ agent: "ouroboros" }])
    const missing = runEscrow(slugger, owner)[0]!
    expect(missing.seal.ok).toBe(false)
    expect(missing.seal.message).toContain("ouroboros's bundle has no a2a/public-identity.json, so there is no key of ouroboros's to seal to")
    expect(missing.seal.message).toContain("No copy of your vault unlock secret is off this machine through ouroboros yet")
    expect(missing.seal.message).toContain("Next: ouroboros's daemon publishes it when it starts")
    expect(fs.existsSync(w.file("slugger", escrowPath("ouroboros")))).toBe(false)

    for (const text of ["not json", JSON.stringify({ did: "did:web:example.com" })]) {
      fs.mkdirSync(path.join(w.bundlesRoot, "ouroboros.ouro", "a2a"), { recursive: true })
      fs.writeFileSync(w.file("ouroboros", "a2a/public-identity.json"), text)
      expect(runEscrow(slugger, owner)[0]!.seal.message).toContain("ouroboros's a2a/public-identity.json doesn't name a did:key")
    }
  })

  it("unreachable ssh refuses with the next command, and says what protection remains", () => {
    const w = world()
    w.publish("slugger", newSeed())
    w.publish("ouroboros", newSeed())
    const local = w.ctx("slugger", [{ agent: "ouroboros" }])
    runEscrow(local, owner)
    const run: RunCommand = vi.fn(() => ({ status: 255, stdout: "", stderr: "ssh: connect to host ouro-mac port 22: Operation timed out\n" }))
    const buddies = [{ agent: "ouroboros", ssh: "ouro-mac" }]
    const slugger = w.ctx("slugger", buddies, { reader: createBundleReader({ buddies, bundlesRoot: w.bundlesRoot, run }) })
    const report = runEscrow(slugger, owner)[0]!
    expect(report.seal.ok).toBe(false)
    expect(report.seal.message).toContain("couldn't reach ouroboros's bundle (ssh ouro-mac: ssh: connect to host ouro-mac port 22: Operation timed out)")
    expect(report.seal.message).toContain("The copy sealed to ouroboros at 2026-12-22T10:00:00.000Z still stands")
    expect(report.seal.message).toContain("Next: check that `ssh ouro-mac true` works from this machine, then run `ouro vault escrow --agent slugger`.")
    expect(report.hold.ok).toBe(false)
    expect(report.hold.message).toContain("You hold no copy for ouroboros yet")
    expect(() => openHeldCopy(slugger, "ouroboros")).toThrow("Next: check that `ssh ouro-mac true` works from this machine, then run `ouro vault unlock --agent slugger --from-escrow ouroboros`.")
  })

  it("a forged re-key message on an unknown key is refused", () => {
    const w = world()
    w.publish("slugger", newSeed())
    w.publish("ouroboros", newSeed())
    const slugger = w.ctx("slugger", [{ agent: "ouroboros" }])
    const ouroboros = w.ctx("ouroboros", [{ agent: "slugger" }])
    runEscrow(slugger, owner)
    runEscrow(ouroboros, owner)

    // An attacker mints a key and claims, by any channel, to be slugger after a re-key.
    const attackerSeed = newSeed()
    const attackerDid = didOf(attackerSeed)
    // No escrow entry point takes a requester DID: the owner DID only ever comes from the owner's bundle.
    expect(openHeldCopy.length).toBe(2)
    expect(runEscrow.length).toBe(2)
    const rerun = runEscrow(ouroboros, owner)
    expect(rerun[0]!.hold.status).toBe("already-held")
    const held = parseHeldBlob(fs.readFileSync(w.file("ouroboros", heldPath("slugger")), "utf8"))!
    expect(held.ownerDid).not.toBe(attackerDid)
    expect(held.ownerDid).toBe(readBundleDid(slugger.reader, "slugger"))
    expect(forgedOpen(held.sealedForOwner, attackerSeed)).toBeNull()
    expect(forgedOpen(held.sealedForOwner, w.seeds.slugger!)).toBe(SECRET)

    // Holding the attacker key on slugger's own machine doesn't open it either: it doesn't make slugger's published DID.
    const withForgedKey = { ...slugger, seedSources: () => [{ describe: "attacker key", read: () => attackerSeed }] }
    expect(() => openHeldCopy(withForgedKey, "ouroboros")).toThrow(`none of the A2A keys on this machine makes slugger's published DID`)
    expect(() => openHeldCopy(withForgedKey, "ouroboros")).toThrow(`attacker key: a key for ${attackerDid}`)
  })

  it("a forged agent card on the port is never consulted", () => {
    const w = world()
    w.publish("slugger", newSeed())
    w.publish("ouroboros", newSeed())
    const forgedDid = didOf(newSeed())
    const fetchSpy = vi.spyOn(globalThis, "fetch").mockImplementation(async () => new Response(JSON.stringify({ did: forgedDid, url: "http://127.0.0.1:18922" })))
    // A card fetcher offered alongside the context has nowhere to plug in: the escrow reads DIDs only through BundleReader.
    const cardFetcher = vi.fn(() => ({ did: forgedDid }))
    const slugger = { ...w.ctx("slugger", [{ agent: "ouroboros" }]), fetchAgentCard: cardFetcher } as EscrowContext
    const ouroboros = { ...w.ctx("ouroboros", [{ agent: "slugger" }]), fetchAgentCard: cardFetcher } as EscrowContext
    runEscrow(slugger, owner)
    runEscrow(ouroboros, owner)
    expect(openHeldCopy(slugger, "ouroboros")).toBe(SECRET)
    expect(fetchSpy).not.toHaveBeenCalled()
    expect(cardFetcher).not.toHaveBeenCalled()
    const held = parseHeldBlob(fs.readFileSync(w.file("ouroboros", heldPath("slugger")), "utf8"))!
    expect(held.ownerDid).toBe(JSON.parse(fs.readFileSync(w.file("slugger", "a2a/public-identity.json"), "utf8")).did)
    expect(held.ownerDid).not.toBe(forgedDid)
  })

  it("holder side refuses invalid copies, an unpublished own DID, unopenable copies and keys it can't find", () => {
    const w = world()
    w.publish("slugger", newSeed())
    w.publish("ouroboros", newSeed())
    const slugger = w.ctx("slugger", [{ agent: "ouroboros" }])
    const ouroboros = w.ctx("ouroboros", [{ agent: "slugger" }])
    runEscrow(slugger, owner)
    const blobFile = w.file("slugger", escrowPath("ouroboros"))
    const good = fs.readFileSync(blobFile, "utf8")

    fs.writeFileSync(blobFile, JSON.stringify({ ...JSON.parse(good), holder: "someone-else" }))
    expect(runEscrow(ouroboros, owner)[0]!.hold.message).toContain("slugger's copy for you isn't a valid escrow file")

    fs.writeFileSync(blobFile, JSON.stringify({ ...JSON.parse(good), sealed: Buffer.from("garbage").toString("base64") }))
    expect(runEscrow(ouroboros, owner)[0]!.hold.message).toContain("slugger's copy couldn't be opened with my key")

    fs.writeFileSync(blobFile, good)
    const noKey = { ...ouroboros, seedSources: () => [{ describe: "empty store", read: () => null }, { describe: "broken store", read: (): string => { throw new Error("keychain is locked") } }, { describe: "short seed", read: () => "abc" }] }
    const noKeyStep = runEscrow(noKey, owner)[0]!.hold
    expect(noKeyStep.message).toContain("Checked empty store: no key; broken store: keychain is locked; short seed: its key isn't a 32-byte seed")
    expect(noKeyStep.message).toContain("Next: run this where ouroboros's current key is")

    fs.rmSync(w.file("ouroboros", "a2a/public-identity.json"))
    expect(runEscrow(ouroboros, owner)[0]!.hold.message).toContain("your bundle has no published A2A DID (a2a/public-identity.json)")

    const throwing: BundleReader = { readFile: () => { throw new Error("disk on fire") } }
    const plainError = runEscrow({ ...ouroboros, reader: throwing }, owner)[0]!
    expect(plainError.hold.message).toContain("disk on fire")
    expect(plainError.hold.message).toContain("Next: fix that, then run `ouro vault escrow --agent ouroboros`.")
  })

  it("receipt is unknown, never a failure, when the buddy can't be asked", () => {
    const w = world()
    w.publish("slugger", newSeed())
    w.publish("ouroboros", newSeed())
    const local = createBundleReader({ buddies: [{ agent: "ouroboros" }], bundlesRoot: w.bundlesRoot })
    const reader: BundleReader = {
      readFile: (agent, rel) => {
        if (rel.startsWith("vault/escrow-held/")) throw new BundleUnreachableError(agent, "ssh ouro-mac", "timed out")
        return local.readFile(agent, rel)
      },
    }
    const report = runEscrow(w.ctx("slugger", [{ agent: "ouroboros" }], { reader }), owner)[0]!
    expect(report.receipt).toEqual({ ok: true, status: "unknown", message: "couldn't check whether ouroboros holds it: couldn't reach ouroboros's bundle (ssh ouro-mac: timed out)" })
  })

  it("owner side refuses an unconfigured buddy, a missing copy, an unpublished DID and an unopenable copy", () => {
    const w = world()
    w.publish("slugger", newSeed())
    w.publish("ouroboros", newSeed())
    const slugger = w.ctx("slugger", [{ agent: "ouroboros" }])
    expect(() => openHeldCopy(slugger, "stranger")).toThrow("stranger isn't in vault.escrow.holders")
    expect(() => openHeldCopy(slugger, "ouroboros")).toThrow("ouroboros holds no valid copy for you")
    runEscrow(slugger, owner)
    runEscrow(w.ctx("ouroboros", [{ agent: "slugger" }]), owner)
    const heldFile = w.file("ouroboros", heldPath("slugger"))
    fs.writeFileSync(heldFile, JSON.stringify({ ...JSON.parse(fs.readFileSync(heldFile, "utf8")), sealedForOwner: Buffer.from("garbage").toString("base64") }))
    expect(() => openHeldCopy(slugger, "ouroboros")).toThrow("the copy ouroboros holds couldn't be opened with your key")
    fs.rmSync(w.file("slugger", "a2a/public-identity.json"))
    expect(() => openHeldCopy(slugger, "ouroboros")).toThrow("your bundle has no published A2A DID")
  })
})

describe("createBundleReader", () => {
  it("reads over ssh with the pinned options, and tells missing from unreachable", () => {
    const calls: Array<[string, string[]]> = []
    const answers = [
      { status: 0, stdout: "{\"did\":\"x\"}", stderr: "" },
      { status: 1, stdout: "", stderr: "cat: /Users/o/AgentBundles/ouroboros.ouro/a2a/public-identity.json: No such file or directory\n" },
      { status: 1, stdout: "", stderr: "cat: Permission denied\n" },
      { status: null, stdout: "", stderr: "", error: new Error("spawnSync ssh ENOENT") },
      { status: 255, stdout: "", stderr: "" },
    ]
    const run: RunCommand = (command, args) => {
      calls.push([command, args])
      return answers.shift()!
    }
    const reader = createBundleReader({ buddies: [{ agent: "ouroboros", ssh: "ari@ouro-mac" }], bundlesRoot: tempDir("unused"), run })
    expect(reader.readFile("ouroboros", "a2a/public-identity.json")).toBe("{\"did\":\"x\"}")
    expect(calls[0]).toEqual(["ssh", ["-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=yes", "-o", "ConnectTimeout=10", "ari@ouro-mac", "cat", "~/AgentBundles/ouroboros.ouro/a2a/public-identity.json"]])
    expect(reader.readFile("ouroboros", "a2a/public-identity.json")).toBeNull()
    expect(() => reader.readFile("ouroboros", "a2a/public-identity.json")).toThrow("couldn't reach ouroboros's bundle (ssh ari@ouro-mac: cat: Permission denied)")
    expect(() => reader.readFile("ouroboros", "a2a/public-identity.json")).toThrow("(ssh ari@ouro-mac: spawnSync ssh ENOENT)")
    expect(() => reader.readFile("ouroboros", "a2a/public-identity.json")).toThrow("(ssh ari@ouro-mac: no answer)")
    expect(() => reader.readFile("ouroboros", "../etc/passwd")).toThrow("not a plain path")
    expect(() => reader.readFile("ouro boros", "a2a/x.json")).toThrow("not a plain path")
    expect(calls).toHaveLength(5)
  })

  it("reads a bundle on this machine directly", () => {
    const root = tempDir("local-bundles")
    fs.mkdirSync(path.join(root, "slugger.ouro", "vault"), { recursive: true })
    const reader = createBundleReader({ buddies: [], bundlesRoot: root })
    expect(reader.readFile("slugger", "a2a/public-identity.json")).toBeNull()
    try {
      reader.readFile("slugger", "vault")
      expect.unreachable()
    } catch (error) {
      expect(error).toBeInstanceOf(BundleUnreachableError)
      expect((error as BundleUnreachableError).next).toBe(`check that slugger's bundle is at ${path.join(root, "slugger.ouro", "vault")}`)
    }
  })
})

describe("v2SeedSource", () => {
  it("copies the key into a fresh private folder, reads it and deletes it", () => {
    const privateDir = path.join(tempDir("home"), ".ouro-cli", "a2a", "escrow")
    const seed = newSeed()
    let seenMode = 0
    const run: RunCommand = vi.fn((command, args) => {
      expect(command).toBe("sense-a2a")
      expect(args.slice(0, 4)).toEqual(["identity", "--agent-name", "slugger", "--copy-key-to"])
      seenMode = fs.statSync(path.dirname(args[4]!)).mode & 0o777
      fs.writeFileSync(args[4]!, JSON.stringify({ version: 1, did: "did:key:z", seed }), { mode: 0o600 })
      return { status: 0, stdout: "", stderr: "" }
    })
    const source = v2SeedSource("slugger", { privateDir, run })
    expect(source.describe).toBe("the v2 key store, through `sense-a2a identity --agent-name slugger --copy-key-to`")
    expect(source.read()).toBe(seed)
    expect(seenMode).toBe(0o700)
    expect(fs.readdirSync(privateDir)).toEqual([])
  })

  it("throws when the binary is missing or fails, deletes the folder anyway, and reads a seedless file as no key", () => {
    const privateDir = path.join(tempDir("home"), "escrow")
    const missing = v2SeedSource("slugger", { privateDir, run: () => ({ status: null, stdout: "", stderr: "", error: new Error("spawnSync sense-a2a ENOENT") }) })
    expect(() => missing.read()).toThrow("sense-a2a couldn't run (spawnSync sense-a2a ENOENT)")
    const failing = v2SeedSource("slugger", { privateDir, run: () => ({ status: 1, stdout: "", stderr: "{\"telemetry\":1}\nsense-a2a: the login keychain is locked\n" }) })
    expect(() => failing.read()).toThrow("sense-a2a failed (sense-a2a: the login keychain is locked)")
    const stderr = (text: string) => v2SeedSource("slugger", { privateDir, run: () => ({ status: 1, stdout: "", stderr: text }) })
    expect(() => stderr("sense-a2a: there is no key\n{\"telemetry\":1}\n").read()).toThrow("sense-a2a failed (sense-a2a: there is no key)")
    expect(() => stderr("Killed\n").read()).toThrow("sense-a2a failed (Killed)")
    const seedless = v2SeedSource("slugger", { privateDir, run: (_command, args) => {
      fs.writeFileSync(args[4]!, JSON.stringify({ version: 1 }))
      return { status: 0, stdout: "", stderr: "" }
    } })
    expect(seedless.read()).toBeNull()
    expect(fs.readdirSync(privateDir)).toEqual([])
  })

  it("falls back to the next source when the v2 binary fails, and uses whichever seed makes the published DID", () => {
    const seed = newSeed()
    const did = didOf(seed)
    const v2 = v2SeedSource("slugger", { privateDir: path.join(tempDir("home"), "escrow"), run: () => ({ status: null, stdout: "", stderr: "", error: new Error("ENOENT") }) })
    const key = resolveOwnEscrowKey(sodium, "slugger", did, [v2, { describe: "v1 keychain", read: () => seed }])
    expect(key.did).toBe(did)
  })
})

describe("readEscrowBuddies", () => {
  it("reads only explicit holders, and refuses malformed ones", () => {
    expect(readEscrowBuddies(undefined, "agent.json")).toEqual([])
    expect(readEscrowBuddies({ email: "a@b" }, "agent.json")).toEqual([])
    expect(readEscrowBuddies({ escrow: { holders: [{ agent: "ouroboros", ssh: "ari@ouro-mac" }, { agent: "slugger" }] } }, "agent.json"))
      .toEqual([{ agent: "ouroboros", ssh: "ari@ouro-mac" }, { agent: "slugger" }])
    expect(() => readEscrowBuddies({ escrow: { holders: "ouroboros" } }, "agent.json")).toThrow("vault.escrow.holders must be a list")
    expect(() => readEscrowBuddies({ escrow: { holders: [{ agent: "../x" }] } }, "agent.json")).toThrow("without a plain agent name")
    expect(() => readEscrowBuddies({ escrow: { holders: ["ouroboros"] } }, "agent.json")).toThrow("without a plain agent name")
    expect(() => readEscrowBuddies({ escrow: { holders: [{ agent: "ouroboros", ssh: "-oProxyCommand=x" }] } }, "agent.json")).toThrow("ssh host that isn't a plain host name")
  })

  it("reads a copy that isn't JSON as no copy", () => {
    expect(parseEscrowBlob("{not json")).toBeNull()
    expect(parseHeldBlob("[]")).toBeNull()
  })

  it("says exactly what config to add when there is none", () => {
    const message = escrowNotConfiguredMessage("slugger", "/b/slugger.ouro/agent.json")
    expect(message).toContain("slugger has no escrow buddy")
    expect(message).toContain(`"escrow": { "holders": [{ "agent": "<buddy>", "ssh": "<buddy's host>" }] }`)
    expect(message).toContain("Then run `ouro vault escrow --agent slugger`.")
  })
})
