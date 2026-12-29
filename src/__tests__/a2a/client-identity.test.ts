import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest"
import { didKeyIdentityFromEd25519, ready, type Sodium } from "@ouro.bot/friends/a2a-client"
import type { A2AKeySlot } from "../../a2a/key-store"

/** Named slots over one map, so a test can seed, empty or break the store. */
const store = vi.hoisted(() => ({ keys: new Map<string, string>(), spares: new Map<string, string>(), kind: "macos-keychain", drops: false, addFails: false, addTimesOut: false, locked: false, timedOut: false, sealBroken: false, hadCopy: undefined as boolean | undefined }))
vi.mock("node:os", async (original) => ({ ...await original<typeof os>() }))
vi.mock("../../a2a/key-store", () => {
  const at = (describe: string): A2AKeySlot => ({
    kind: store.kind as A2AKeySlot["kind"], describe,
    read: (options) => { store.hadCopy = options?.haveCopy; if (store.timedOut) throw new Error("the keychain did not respond; it may be locked"); if (store.locked) throw new Error("User interaction is not allowed."); return store.keys.get(describe) ?? null },
    add: (seed, options) => { store.hadCopy = options?.haveCopy; if (store.addTimesOut) throw Object.assign(new Error("failed to store it: the keychain did not respond"), { code: "keychain-refused" }); if (store.addFails) throw new Error("no keychain"); if (!store.drops) store.keys.set(describe, seed) },
    ...(store.kind === "sealed-file" ? {} : { spare: (did: string) => ({
      describe: "sealed-file",
      read: () => { if (store.sealBroken) throw new Error("sealed on another machine"); return store.spares.get(did) ?? null },
      write: (seed: string) => { if (store.sealBroken) throw new Error("no machine identity"); store.spares.set(did, seed) },
    }) }),
  })
  return { a2aKeySlot: (account: string) => at(`macos-keychain (service bot.ouro.a2a, account ${account})`), a2aKeySlotAt: (described: string) => described.startsWith("macos-keychain") ? at(described) : null }
})
import { copyA2AIdentityForV2, defaultA2AIdentityFile, loadOrMintA2AIdentityFile } from "../../a2a/identity"

let sodium: Sodium
let dir: string
let file: string
beforeAll(async () => { sodium = await ready() })
beforeEach(() => {
  store.keys.clear(); store.spares.clear(); store.kind = "macos-keychain"; store.drops = false; store.addFails = false; store.addTimesOut = false; store.locked = false; store.timedOut = false; store.sealBroken = false
  dir = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), "a2a-client-id-")))
  file = path.join(dir, "keys", "client.json")
})
afterEach(() => { vi.restoreAllMocks(); fs.rmSync(dir, { recursive: true, force: true }) })

const key = () => {
  const raw = sodium.randombytes_buf(32)
  const kp = sodium.crypto_sign_seed_keypair(raw)
  return { seed: Buffer.from(raw).toString("base64url"), did: didKeyIdentityFromEd25519({ sodium, ed25519Pub: kp.publicKey, ed25519Priv: kp.privateKey }).did }
}
const onDisk = (at = file) => JSON.parse(fs.readFileSync(at, "utf8")) as Record<string, unknown>
function plaintext(extra: Record<string, unknown> = {}, at = file) {
  const made = key()
  fs.mkdirSync(path.dirname(at), { recursive: true })
  fs.writeFileSync(at, JSON.stringify({ version: 1, did: made.did, seed: made.seed, ...extra }), { mode: 0o600 })
  return made
}
const load = (over: Partial<Parameters<typeof loadOrMintA2AIdentityFile>[0]> = {}) => loadOrMintA2AIdentityFile({ filePath: file, sodium, isRoot: false, ...over })
const slotName = () => `macos-keychain (service bot.ouro.a2a, account ${file})`

describe("loadOrMintA2AIdentityFile", () => {
  it("makes a key once, keeps it in the store, and leaves only its name on disk", async () => {
    const minted = await load()
    expect(minted.keptIn).toBe(slotName())
    expect(onDisk()).toEqual({ version: 1, did: minted.did, movedTo: slotName(), note: expect.stringContaining("no longer holds a key") })
    expect(fs.statSync(path.dirname(file)).mode & 0o777).toBe(0o700)
    expect((await loadOrMintA2AIdentityFile({ filePath: file })).did).toBe(minted.did)
  })

  it("moves an existing plaintext key in place, with the same DID, and takes it off the disk", async () => {
    const old = plaintext()
    const moved = await load()
    expect(moved.did).toBe(old.did)
    expect(store.keys.get(slotName())).toBe(old.seed)
    for (const name of fs.readdirSync(path.dirname(file))) expect(fs.readFileSync(path.join(path.dirname(file), name), "utf8")).not.toContain(old.seed)
    expect((await load()).did).toBe(old.did)
  })

  it("finishes a move that stopped after the store took the key", async () => {
    const old = plaintext()
    store.keys.set(slotName(), old.seed)
    expect((await load()).did).toBe(old.did)
    expect(onDisk().seed).toBeUndefined()
  })

  it("keeps the file's key when the store did not keep it", async () => {
    const old = plaintext()
    store.drops = true
    await expect(load()).rejects.toThrow()
    expect(onDisk().seed).toBe(old.seed)
  })

  it("changes nothing when the store already holds another key", async () => {
    const old = plaintext()
    const other = key()
    store.keys.set(slotName(), other.seed)
    await expect(load()).rejects.toThrow(`holds ${old.did}, but ${slotName()} already keeps ${other.did}. Nothing was changed.`)
    expect(onDisk().seed).toBe(old.seed)
    expect(store.keys.get(slotName())).toBe(other.seed)
  })

  it("uses the stored key when the file is gone", async () => {
    const minted = await load()
    fs.rmSync(file)
    expect((await load()).did).toBe(minted.did)
    expect(onDisk().did).toBe(minted.did)
  })

  it("never makes a new key for a moved file whose key is missing, different or in a store it can't read", async () => {
    const minted = await load()
    store.keys.clear(); store.spares.clear()
    await expect(load()).rejects.toThrow(/has none now\. No new key was made/)
    const other = key()
    store.keys.set(slotName(), other.seed)
    await expect(load()).rejects.toThrow(`is for ${minted.did}, but ${slotName()} holds ${other.did}`)
    fs.writeFileSync(file, JSON.stringify({ version: 1, did: minted.did, movedTo: "hsm (service a, account b)" }))
    await expect(load()).rejects.toThrow("which ouro can't read")
    // v2 may write no DID; the stored key then says who it is.
    fs.writeFileSync(file, JSON.stringify({ version: 1, movedTo: slotName() }))
    expect((await load()).did).toBe(other.did)
    // Without a DID nothing says which sealed copy is this identity's, so none is guessed.
    store.keys.clear()
    await expect(load()).rejects.toThrow("says its key (DID not recorded) is in")
  })

  it("keeps the DID when the keychain is lost, and gives the new keychain the key back", async () => {
    const old = plaintext()
    await load()
    store.keys.clear()
    expect(await load()).toMatchObject({ did: old.did, keptIn: slotName() })
    expect(store.keys.get(slotName())).toBe(old.seed)
  })

  it("keeps the DID while the keychain is locked, broken or holds someone else's key, and leaves that key alone", async () => {
    const old = plaintext()
    await load()
    store.locked = true
    expect(await load()).toMatchObject({ did: old.did, keptIn: "sealed-file" })
    store.locked = false
    const other = key()
    store.keys.set(slotName(), other.seed)
    expect(await load()).toMatchObject({ did: old.did, keptIn: "sealed-file" })
    expect(store.keys.get(slotName())).toBe(other.seed)
    store.keys.clear(); store.addFails = true
    expect(await load()).toMatchObject({ did: old.did, keptIn: "sealed-file" })
  })

  it("uses the sealed copy after a timeout, or fails without minting when no copy exists", async () => {
    const minted = await load()
    const original = fs.readFileSync(file, "utf8")
    store.timedOut = true
    expect(await load()).toMatchObject({ did: minted.did, seed: minted.seed, keptIn: "sealed-file" })
    expect(store.hadCopy).toBe(true)
    expect(fs.readFileSync(file, "utf8")).toBe(original)
    expect(store.keys.get(slotName())).toBe(minted.seed)
    store.spares.clear()
    await expect(load()).rejects.toThrow("the keychain did not respond; it may be locked")
    expect(store.hadCopy).toBe(false)
    expect(fs.readFileSync(file, "utf8")).toBe(original)
    expect(store.keys.get(slotName())).toBe(minted.seed)
    fs.rmSync(file)
    await expect(load()).rejects.toThrow("the keychain did not respond; it may be locked")
    expect(fs.existsSync(file)).toBe(false)
    expect(store.keys.get(slotName())).toBe(minted.seed)
  })

  it("keeps every key when the keychain says it has none, then never answers the save", async () => {
    const old = plaintext()
    store.addTimesOut = true
    expect(await load()).toMatchObject({ did: old.did, keptIn: expect.stringContaining(`plaintext file (${file}), until`) })
    expect(store.hadCopy).toBe(true)
    expect(onDisk().seed).toBe(old.seed)
    store.addTimesOut = false
    await load()
    store.keys.clear(); store.addTimesOut = true
    expect(await load()).toMatchObject({ did: old.did, keptIn: "sealed-file" })
    expect(store.hadCopy).toBe(true)
    fs.rmSync(file)
    await expect(load()).rejects.toThrow("the keychain did not respond")
    expect(store.hadCopy).toBe(false)
    expect(fs.existsSync(file)).toBe(false)
  })

  it("uses a plaintext key where it is while the store can't be reached, and moves it once it can", async () => {
    const old = plaintext()
    store.locked = true
    expect(await load()).toMatchObject({ did: old.did, keptIn: expect.stringContaining(`plaintext file (${file}), until`) })
    expect(store.hadCopy).toBe(true)
    expect(onDisk().seed).toBe(old.seed)
    fs.rmSync(file)
    await expect(load()).rejects.toThrow("User interaction is not allowed.")
    plaintext({ did: old.did, seed: old.seed })
    store.locked = false
    expect(await load()).toMatchObject({ did: old.did, keptIn: slotName() })
    expect(onDisk().seed).toBeUndefined()
  })

  it("seals a copy of a key that was moved before there were copies", async () => {
    const minted = await load()
    store.spares.clear()
    await load()
    expect(store.spares.get(minted.did)).toBe(minted.seed)
  })

  it("starts a new identity when both the key and the file are deleted, and keeps the old one's copy apart", async () => {
    const old = await load()
    store.keys.clear(); fs.rmSync(file)
    const fresh = await load()
    expect(fresh.did).not.toBe(old.did)
    expect(store.spares.get(old.did)).toBe(old.seed)
    expect(store.spares.get(fresh.did)).toBe(fresh.seed)
  })

  it("works without a sealed copy, and then says why the keychain failed", async () => {
    store.sealBroken = true
    const minted = await load()
    expect((await load()).did).toBe(minted.did)
    store.locked = true
    await expect(load()).rejects.toThrow("User interaction is not allowed.")
  })

  it("uses a store that needs no copy", async () => {
    store.kind = "sealed-file"
    const minted = await load()
    expect((await load()).did).toBe(minted.did)
    store.keys.clear()
    await expect(load()).rejects.toThrow(/No new key was made/)
  })

  it("refuses a key file others can read, one with no key, and one whose DID is not its key's", async () => {
    plaintext()
    fs.chmodSync(file, 0o644)
    await expect(load()).rejects.toThrow(/readable by group or other/)
    fs.rmSync(file)
    plaintext({ seed: undefined })
    await expect(load()).rejects.toThrow(/has no seed/)
    fs.rmSync(file)
    plaintext({ did: "did:key:zOther" })
    await expect(load()).rejects.toThrow(/may be damaged\. Nothing was changed/)
    expect(store.keys.size).toBe(0)
  })

  it("moves the key a link points at, not the link", async () => {
    const real = path.join(dir, "real.json")
    const old = plaintext({}, real)
    fs.mkdirSync(path.dirname(file))
    fs.symlinkSync(real, file)
    expect((await load()).did).toBe(old.did)
    expect(fs.lstatSync(file).isSymbolicLink()).toBe(true)
    expect(onDisk(real).seed).toBeUndefined()
  })

  it("keeps the default file's key under the account v2 also looks in, and won't move another user's as root", async () => {
    vi.spyOn(os, "homedir").mockReturnValue(dir)
    const at = path.join(dir, ".ouro-cli", "a2a", "client-identity.json")
    expect(defaultA2AIdentityFile()).toBe(at)
    const old = plaintext({}, at)
    await expect(load({ filePath: at, isRoot: true })).rejects.toThrow(/refusing to use .* as root.*Nothing was changed/)
    expect(onDisk(at).seed).toBe(old.seed)
    expect(await load({ filePath: at })).toMatchObject({ did: old.did, keptIn: "macos-keychain (service bot.ouro.a2a, account default)" })
  })

  it("leaves a key file root names itself where only root can read it", async () => {
    const minted = await load({ isRoot: true })
    expect(minted.keptIn).toBe(`root-only file (${file})`)
    expect(fs.statSync(file).mode & 0o777).toBe(0o600)
    expect((await load({ isRoot: true })).did).toBe(minted.did)
    expect(store.keys.size).toBe(0)
  })
})

describe("copyA2AIdentityForV2", () => {
  it("copies an agent's vault key to where v2 looks, and never over another key", async () => {
    const mine = await load()
    const where = "macos-keychain (service bot.ouro.a2a, account slugger)"
    expect(await copyA2AIdentityForV2("slugger", mine)).toBe(where)
    expect(await copyA2AIdentityForV2("slugger", mine)).toBe(where)
    expect(store.keys.get(where)).toBe(mine.seed)
    store.keys.set(where, key().seed)
    await expect(copyA2AIdentityForV2("slugger", mine)).rejects.toThrow(/slugger's vault holds .* already keeps .*Nothing was changed/)
  })

  it("says so when this machine has no store v2 reads", async () => {
    const mine = await load()
    store.kind = "sealed-file"
    await expect(copyA2AIdentityForV2("slugger", mine)).rejects.toThrow("Nothing was copied")
  })
})
