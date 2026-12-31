import * as crypto from "node:crypto"
import * as fs from "node:fs"
import * as path from "node:path"
import * as os from "node:os"
import { didKeyIdentityFromEd25519, ready, type DidKeyIdentity, type Sodium } from "@ouro.bot/friends/a2a-client"
import { emitNervesEvent } from "../nerves/runtime"
import {
  mergeMachineRuntimeCredentialConfig,
  readMachineRuntimeCredentialConfig,
  refreshMachineRuntimeCredentialConfig,
  type RuntimeCredentialConfig,
} from "../heart/runtime-credentials"
import { getAgentRoot } from "../heart/identity"
import { loadOrCreateMachineIdentity } from "../heart/machine-identity"
import { writeJsonAtomicSync } from "../heart/atomic-file"
import { withFileLock } from "../heart/file-lock"
import { isV2Bundle } from "../heart/daemon/v2-daemon"
import { a2aKeySlot, a2aKeySlotAt, type A2AKeySlot } from "./key-store"
import { addOwnKeyHandoff, readOwnKeyHandoffs, signKeyHandoff, type KeyHandoff } from "./key-handoff"

/**
 * The agent's self A2A cryptographic identity: a did:key over an Ed25519 seed.
 *
 * The 32-byte seed is the durable secret (stored in the machine-local vault item
 * under `a2a.identity.ed25519Seed`). Everything else here is derived
 * deterministically from that seed via libsodium, so a reload reproduces the same
 * DID. The harness never persists raw key material beyond the seed.
 */
export interface A2AIdentity extends DidKeyIdentity {
  /** The base64url-encoded 32-byte Ed25519 seed this identity was derived from. */
  seed: string
  /** The signed handoffs from this agent's earlier keys, when it has changed its key. Every sealed message carries them. */
  handoffs?: KeyHandoff[]
}

/** The number of raw bytes in an Ed25519 seed. */
const ED25519_SEED_BYTES = 32

/** The machine-config key path for the persisted seed: `a2a.identity.ed25519Seed`. */
function a2aIdentityConfig(config: RuntimeCredentialConfig): Record<string, unknown> | undefined {
  const a2a = config.a2a
  if (!a2a || typeof a2a !== "object" || Array.isArray(a2a)) return undefined
  const identity = (a2a as { identity?: unknown }).identity
  if (!identity || typeof identity !== "object" || Array.isArray(identity)) return undefined
  return identity as Record<string, unknown>
}

/** Read the stored Ed25519 seed string from a machine-config object, or undefined. */
export function readStoredA2ASeed(config: RuntimeCredentialConfig): string | undefined {
  const identity = a2aIdentityConfig(config)
  const seed = identity?.ed25519Seed
  return typeof seed === "string" && seed.length > 0 ? seed : undefined
}

/** Decode + validate a stored seed string into 32 raw bytes. Throws on malformed. */
function decodeSeed(seedString: string): Uint8Array {
  let decoded: Buffer
  try {
    decoded = Buffer.from(seedString, "base64url")
  } catch {
    /* v8 ignore next -- Buffer.from(base64url) does not throw on bad chars; this guards future decoders @preserve */
    throw new Error("malformed A2A identity seed: not decodable")
  }
  // base64url is lenient (it silently drops invalid chars), so the length check is
  // the real gate: a real Ed25519 seed is exactly 32 bytes.
  if (decoded.length !== ED25519_SEED_BYTES) {
    throw new Error(`malformed A2A identity seed: expected ${ED25519_SEED_BYTES}-byte seed, got ${decoded.length}`)
  }
  return new Uint8Array(decoded)
}

/** Mint a fresh 32-byte Ed25519 seed (Node keygen → JWK `d`, the raw seed). */
function mintSeed(): Uint8Array {
  const { privateKey } = crypto.generateKeyPairSync("ed25519")
  const jwk = privateKey.export({ format: "jwk" })
  /* v8 ignore next -- Node always emits the `d` field for an Ed25519 private JWK; guard protects future runtimes @preserve */
  if (typeof jwk.d !== "string") throw new Error("failed to mint A2A identity seed: missing JWK d")
  return decodeSeed(jwk.d)
}

/** Derive the full did:key identity from a 32-byte seed (deterministic). */
function deriveIdentity(sodium: Sodium, seed: Uint8Array): A2AIdentity {
  const keypair = sodium.crypto_sign_seed_keypair(seed)
  const didIdentity = didKeyIdentityFromEd25519({
    sodium,
    ed25519Pub: keypair.publicKey,
    ed25519Priv: keypair.privateKey,
  })
  return { ...didIdentity, seed: Buffer.from(seed).toString("base64url") }
}

export interface LoadOrMintA2AIdentityInput {
  agentName: string
  sodium: Sodium
  /** The machine-local runtime config object (carries `a2a.identity.ed25519Seed`). */
  config: RuntimeCredentialConfig
  /** Persist the merged machine config when a fresh seed is minted. */
  upsert: (config: RuntimeCredentialConfig) => Promise<void>
  /** The DID this agent's bundle already publishes, if any. With one, a missing seed is a lost key, so no new one is made. */
  publishedDid?: string | null
}

/**
 * Load the agent's A2A identity from the machine-local config, or mint + persist
 * one on first use. A malformed stored seed FAILS FAST (it never silently
 * re-mints, which would change the agent's DID). The mint path persists the new
 * seed via `upsert` before deriving; the load path performs no writes.
 */
export async function loadOrMintA2AIdentity(input: LoadOrMintA2AIdentityInput): Promise<A2AIdentity> {
  const stored = readStoredA2ASeed(input.config)
  if (stored) {
    // Load path: a malformed seed throws (no re-mint).
    const seed = decodeSeed(stored)
    const identity = deriveIdentity(input.sodium, seed)
    emitNervesEvent({
      component: "channels",
      event: "channel.a2a_identity_loaded",
      message: "loaded A2A identity from machine config",
      meta: { agentName: input.agentName, did: identity.did },
    })
    return identity
  }

  if (input.publishedDid) {
    emitNervesEvent({
      level: "error",
      component: "channels",
      event: "channel.a2a_identity_key_missing",
      message: "this agent's A2A key is missing; no new one was made",
      meta: { agentName: input.agentName, did: input.publishedDid },
    })
    throw new Error(`${input.agentName}'s A2A key for ${input.publishedDid} is missing from this machine's config. No new key was made, because every peer that knows ${input.publishedDid} would refuse it. Put the key back as a2a.identity.ed25519Seed, from the agent's vault or from another machine that runs this agent. If it is gone for good, delete ${PUBLIC_A2A_IDENTITY_FILE} in the agent's bundle to start a new identity, then re-link each peer.`)
  }

  // Mint path: generate a seed, persist it under a2a.identity.*, then derive.
  const seed = mintSeed()
  const seedString = Buffer.from(seed).toString("base64url")
  const a2a = (input.config.a2a && typeof input.config.a2a === "object" && !Array.isArray(input.config.a2a)
    ? input.config.a2a
    : {}) as Record<string, unknown>
  const identityBlock = (a2a.identity && typeof a2a.identity === "object" && !Array.isArray(a2a.identity)
    ? a2a.identity
    : {}) as Record<string, unknown>
  const nextConfig: RuntimeCredentialConfig = {
    ...input.config,
    a2a: { ...a2a, identity: { ...identityBlock, ed25519Seed: seedString } },
  }
  await input.upsert(nextConfig)
  const identity = deriveIdentity(input.sodium, seed)
  emitNervesEvent({
    component: "channels",
    event: "channel.a2a_identity_minted",
    message: "minted new A2A identity and persisted seed to machine config",
    meta: { agentName: input.agentName, did: identity.did },
  })
  return identity
}

/**
 * Load (or mint-on-first-use) THIS agent's own A2A identity from the machine-local
 * runtime config — the convenience entry the main-process tools use to obtain the
 * self identity that signs outbound sealed envelopes. Mirrors the a2a sense
 * entrypoint's load (use a cached seed when present, otherwise refresh machine
 * config → `loadOrMintA2AIdentity` → merge a fresh seed under the right machine
 * id). `sodium` is optional (defaults to `ready()`).
 */
export async function loadSelfA2AIdentity(input: { agentName: string; sodium?: Sodium }): Promise<A2AIdentity> {
  const sodium = input.sodium ?? await ready()
  const machineId = loadOrCreateMachineIdentity({ homeDir: os.homedir() }).machineId
  const cached = readMachineRuntimeCredentialConfig(input.agentName)
  const read = cached.ok && readStoredA2ASeed(cached.config)
    ? cached
    : await refreshMachineRuntimeCredentialConfig(input.agentName, machineId)
  if (!read.ok && read.reason !== "missing") {
    throw new Error(`A2A identity requires readable machine runtime config at ${read.itemPath}: ${read.error}`)
  }
  const config = read.ok ? read.config : {}
  return withOwnKeyHandoffs(getAgentRoot(input.agentName), await loadOrMintA2AIdentity({
    agentName: input.agentName,
    sodium,
    config,
    publishedDid: readPublishedA2ADid(getAgentRoot(input.agentName)),
    upsert: async (next) => {
      const seed = readStoredA2ASeed(next) as string
      await mergeMachineRuntimeCredentialConfig(input.agentName, machineId, { a2a: { identity: { ed25519Seed: seed } } })
    },
  }))
}

/** The identity with the handoffs from its earlier keys, so whatever it signs can be followed by peers that know those. */
export function withOwnKeyHandoffs(agentRoot: string, identity: A2AIdentity): A2AIdentity {
  const handoffs = readOwnKeyHandoffs(agentRoot)
  return handoffs.length > 0 ? { ...identity, handoffs } : identity
}

/**
 * Give this agent a new A2A key on purpose. The old key signs a handoff to the new one, which every later message
 * carries, so trusted peers follow by themselves. The handoff is kept before the key is replaced: the old key can't
 * sign once it is gone, and a handoff to a key that was never used does no harm.
 */
export async function changeSelfA2AKey(input: { agentName: string; sodium?: Sodium }): Promise<{ oldDid: string; newDid: string }> {
  const sodium = input.sodium ?? await ready()
  const agentRoot = getAgentRoot(input.agentName)
  const from = await loadSelfA2AIdentity({ agentName: input.agentName, sodium })
  const to = deriveIdentity(sodium, mintSeed())
  addOwnKeyHandoff(agentRoot, signKeyHandoff({ sodium, from, to, issuedAt: new Date().toISOString() }))
  await mergeMachineRuntimeCredentialConfig(input.agentName, loadOrCreateMachineIdentity({ homeDir: os.homedir() }).machineId, { a2a: { identity: { ed25519Seed: to.seed } } })
  publishOwnA2ADid(agentRoot, to.did)
  return { oldDid: from.did, newDid: to.did }
}

/** Where the agent publishes its own DID inside its bundle: a public value (a DID is a public key), never the seed. */
export const PUBLIC_A2A_IDENTITY_FILE = path.join("a2a", "public-identity.json")

/**
 * Publish this agent's own DID into its bundle so a one-off operator command (which has no vault access) can compare against it
 * through the read-only bundle mount. Best effort: a read-only bundle just means the fallback stays unavailable.
 * An ouro-v2 agent has its own key and publishes it itself, so its file is left alone.
 */
export function publishOwnA2ADid(agentRoot: string, did: string): void {
  try {
    const file = path.join(agentRoot, PUBLIC_A2A_IDENTITY_FILE)
    if (isV2Bundle(agentRoot) || readPublishedA2ADid(agentRoot) === did) return
    fs.mkdirSync(path.dirname(file), { recursive: true })
    fs.writeFileSync(file, `${JSON.stringify({ did }, null, 2)}\n`)
  } catch {
    // The bundle may be mounted read-only; the DID then simply is not published.
  }
}

/**
 * The DID published in the bundle's public identity file, or null when it is absent or malformed. Read-only and ADVISORY: the agent can
 * write its own bundle, so this value is never proof of which key is the agent's. Operator checks may report it, never rely on it alone.
 */
export function readPublishedA2ADid(agentRoot: string): string | null {
  try {
    const parsed = JSON.parse(fs.readFileSync(path.join(agentRoot, PUBLIC_A2A_IDENTITY_FILE), "utf8")) as { did?: unknown }
    return typeof parsed.did === "string" && parsed.did.startsWith("did:key:") ? parsed.did : null
  } catch {
    return null
  }
}

/**
 * This agent's own A2A DID if its seed is already in this process's cached machine config, else null. Strictly read-only: it
 * never mints a seed, never creates the machine identity file and never refreshes the vault, because an operator command only
 * wants to compare, not to create or fetch anything. A one-off root command has no cached config, so it gets null and the caller
 * falls back to the published DID (advisory only, see `readPublishedA2ADid`) and to comparing the DID against the friend records.
 */
export async function readOwnA2ADid(agentName: string): Promise<string | null> {
  try {
    const cached = readMachineRuntimeCredentialConfig(agentName)
    if (!cached.ok || !readStoredA2ASeed(cached.config)) return null
    /* v8 ignore next -- the seed is already stored here, so the load never reaches upsert; it exists only to make minting impossible @preserve */
    const identity = await loadOrMintA2AIdentity({ agentName, sodium: await ready(), config: cached.config, upsert: async () => { throw new Error("readOwnA2ADid never mints") } })
    return identity.did
  } catch {
    return null
  }
}

/** Where `ouro a2a` keeps this machine's client identity file unless `--identity-file` names another. */
export function defaultA2AIdentityFile(): string {
  return path.join(os.homedir(), ".ouro-cli", "a2a", "client-identity.json")
}

export interface A2AFileIdentity extends A2AIdentity {
  /** Where the key is kept, such as `macos-keychain (service bot.ouro.a2a, account default)`. */
  keptIn: string
}

const MOVED_NOTE = "This file no longer holds a key. The key is in the store named in movedTo; `ouro a2a identity` shows it."

/**
 * The A2A identity of a client that is not an ouro agent (for example a coding harness talking to an agent over A2A).
 *
 * The key lives in this machine's key store. The file says only which DID it is and where the key went, in the format
 * v2's `sense-a2a` reads and writes. A file that still holds a key has it moved into the store the first time it is used:
 * the DID stays the same, and the file changes only after the store has given the key back. A copy sealed to this machine
 * stands in when a keychain is lost, locked or replaced; the file's DID says which copy. A key is made only when there is
 * no file and the store has none, and a stored key is never replaced.
 *
 * The one exception is root naming its own file, as the Butler's release gate does inside a container that has no key
 * store: that key stays in a file only root can read, out of reach of the user the agents run as.
 */
export async function loadOrMintA2AIdentityFile(input: { filePath: string; sodium?: Sodium; isRoot?: boolean }): Promise<A2AFileIdentity> {
  const sodium = input.sodium ?? await ready()
  const filePath = fs.existsSync(input.filePath) ? fs.realpathSync(input.filePath) : input.filePath
  const isDefault = path.resolve(input.filePath) === defaultA2AIdentityFile()
  const isRoot = input.isRoot ?? process.geteuid?.() === 0
  // Using another user's key as root would leave them files, and maybe a sealed key, that only root can open.
  if (isRoot && isDefault && fs.statSync(os.homedir()).uid !== 0) throw new Error(`refusing to use ${filePath} as root, because the home folder belongs to another user. Run this as that user, or name a file with --identity-file. Nothing was changed.`)
  const settled = readIdentityFile(filePath)
  if (settled?.movedTo) return readMovedIdentity(sodium, filePath, settled)

  const directory = path.dirname(filePath)
  fs.mkdirSync(directory, { recursive: true, mode: 0o700 })
  if (isRoot && !isDefault) return rootOwnedIdentity(sodium, filePath, settled)
  return withFileLock(directory, path.basename(filePath), () => {
    const file = readIdentityFile(filePath)
    /* v8 ignore next -- only when another process moved the key between the first read and taking the lock @preserve */
    if (file?.movedTo) return readMovedIdentity(sodium, filePath, file)
    const slot = a2aKeySlot(isDefault ? "default" : path.join(fs.realpathSync(directory), path.basename(filePath)))
    return keepInStore(sodium, slot, filePath, file)
  })
}

interface IdentityFile { did?: string; seed?: string; movedTo?: string }

/** Null when there is no file. A file that holds neither a key nor where it went throws, so it is never minted over. */
function readIdentityFile(filePath: string): IdentityFile | null {
  if (!fs.existsSync(filePath)) return null
  const { did, seed, movedTo } = JSON.parse(fs.readFileSync(filePath, "utf8")) as Record<string, unknown>
  if (typeof seed === "string") {
    if ((fs.statSync(filePath).mode & 0o077) !== 0) throw new Error(`A2A identity file ${filePath} is readable by group or other; chmod 600 it`)
  } else if (typeof movedTo !== "string") throw new Error(`A2A identity file ${filePath} has no seed`)
  return { ...(typeof did === "string" ? { did } : {}), ...(typeof seed === "string" ? { seed } : { movedTo: movedTo as string }) }
}

function fileKey(sodium: Sodium, filePath: string, file: IdentityFile): A2AIdentity {
  const identity = deriveIdentity(sodium, decodeSeed(file.seed!))
  if (file.did !== undefined && file.did !== identity.did) throw new Error(`A2A identity file ${filePath} names ${file.did}, but its key makes ${identity.did}, so it may be damaged. Nothing was changed.`)
  return identity
}

function readMovedIdentity(sodium: Sodium, filePath: string, file: IdentityFile): A2AFileIdentity {
  const slot = a2aKeySlotAt(file.movedTo!)
  if (!slot) throw new Error(`A2A identity file ${filePath} says its key is in ${file.movedTo}, which ouro can't read. Move it back to this machine's keychain with sense-a2a.`)
  const spare = file.did === undefined ? null : readSpare(sodium, slot, file.did)
  let stored: A2AIdentity | null = null
  let problem: unknown
  try {
    const seed = slot.read({ haveCopy: spare !== null })
    stored = seed === null ? null : deriveIdentity(sodium, decodeSeed(seed))
  } catch (error) {
    problem = error
  }
  if (stored && (file.did === undefined || file.did === stored.did)) {
    keepSpare(slot, stored)
    return { ...stored, keptIn: slot.describe }
  }
  if (spare) {
    const restored = !stored && !problem && putBack(slot, spare)
    emitNervesEvent({ level: "warn", component: "channels", event: "channel.a2a_client_identity_spare_used", message: "the key store did not have the A2A client key; used the copy sealed to this machine", meta: { did: spare.did, store: slot.kind, restored } })
    return { ...spare, keptIn: restored ? slot.describe : slot.spare!(spare.did).describe }
  }
  if (problem) throw problem
  if (!stored) throw new Error(`A2A identity file ${filePath} says its key (${file.did ?? "DID not recorded"}) is in ${slot.describe}, which has none now. No new key was made, because that would change this identity's DID. If the store is locked or out of this session's sight (as over SSH), unlock it or run where it is; if the key is gone for good, delete the file to start a new identity.`)
  throw new Error(`A2A identity file ${filePath} is for ${file.did}, but ${slot.describe} holds ${stored.did}. Nothing was changed. Delete the file to use the stored key, or put the right key back in the store.`)
}

/** The sealed copy of `did`'s key, or null when there is none this machine can open. */
function readSpare(sodium: Sodium, slot: A2AKeySlot, did: string): A2AIdentity | null {
  try {
    const seed = slot.spare?.(did).read()
    return seed ? deriveIdentity(sodium, decodeSeed(seed)) : null
  } catch (error) {
    emitNervesEvent({ level: "warn", component: "channels", event: "channel.a2a_client_identity_spare_unreadable", message: "could not open the sealed copy of the A2A client key", meta: { reason: String(error) } })
    return null
  }
}

/** Seals a copy of the key in use, unless there is one. The key is already safe in its store, so a failure here only warns. */
function keepSpare(slot: A2AKeySlot, identity: A2AIdentity): void {
  const spare = slot.spare?.(identity.did)
  if (!spare) return
  try {
    if (spare.read() === identity.seed) return
  } catch {
    // An unreadable copy is no use to anyone, so it is written again below.
  }
  try {
    spare.write(identity.seed)
  } catch (error) {
    emitNervesEvent({ level: "warn", component: "channels", event: "channel.a2a_client_identity_spare_failed", message: "could not seal a second copy of the A2A client key; only the key store has it", meta: { did: identity.did, reason: String(error) } })
  }
}

/** Gives an empty store its key back, for v2 and later runs. False when the store would not take it. */
function putBack(slot: A2AKeySlot, identity: A2AIdentity): boolean {
  try {
    slot.add(identity.seed, { haveCopy: true })
    return slot.read({ haveCopy: true }) === identity.seed
  } catch {
    return false
  }
}

/** Puts `identity` in `slot` unless the slot already has it. Reads it back, so the caller can let go of its own copy. */
function addToSlot(sodium: Sodium, slot: A2AKeySlot, identity: A2AIdentity, from: string, haveCopy = false): void {
  const stored = slot.read({ haveCopy })
  if (stored === null) slot.add(identity.seed, { haveCopy })
  const kept = deriveIdentity(sodium, decodeSeed(stored ?? slot.read({ haveCopy }) ?? ""))
  if (kept.did !== identity.did) throw new Error(`${from} holds ${identity.did}, but ${slot.describe} already keeps ${kept.did}. Nothing was changed. Keep the key your peers know: delete the other copy, then run this again.`)
}

function keepInStore(sodium: Sodium, slot: A2AKeySlot, filePath: string, file: IdentityFile | null): A2AFileIdentity {
  // The store can't be reached, as over SSH with a locked keychain. The file still has the key, so use it and move it another time.
  const leaveInFile = (error: unknown): A2AFileIdentity => {
    if (!file) throw error
    const identity = fileKey(sodium, filePath, file)
    emitNervesEvent({ level: "warn", component: "channels", event: "channel.a2a_client_identity_not_moved", message: "could not reach the key store; the A2A client key is still in its plaintext file", meta: { did: identity.did, store: slot.kind, reason: String(error) } })
    return { ...identity, keptIn: `plaintext file (${filePath}), until ${slot.describe} can be reached` }
  }
  let stored: string | null
  try {
    stored = slot.read({ haveCopy: file !== null })
  } catch (error) {
    return leaveInFile(error)
  }
  const identity = file ? fileKey(sodium, filePath, file) : deriveIdentity(sodium, stored === null ? mintSeed() : decodeSeed(stored))
  try {
    addToSlot(sodium, slot, identity, filePath, file !== null)
  } catch (error) {
    // A locked keychain can say it has no such item, then ask for the password to save one.
    if ((error as { code?: unknown }).code === "keychain-refused") return leaveInFile(error)
    throw error
  }
  keepSpare(slot, identity)
  writeJsonAtomicSync(filePath, { version: 1, did: identity.did, movedTo: slot.describe, note: MOVED_NOTE })
  emitNervesEvent({
    component: "channels",
    event: "channel.a2a_client_identity_kept",
    message: "kept the A2A client key in this machine's key store",
    meta: { did: identity.did, store: slot.kind, from: file ? "file" : stored === null ? "new" : "store" },
  })
  return { ...identity, keptIn: slot.describe }
}

function rootOwnedIdentity(sodium: Sodium, filePath: string, file: IdentityFile | null): A2AFileIdentity {
  const identity = file ? fileKey(sodium, filePath, file) : deriveIdentity(sodium, mintSeed())
  if (!file) writeJsonAtomicSync(filePath, { version: 1, did: identity.did, seed: identity.seed })
  return { ...identity, keptIn: `root-only file (${filePath})` }
}

/**
 * Sees to it that ouro-v2 answers as the agent others already know, before its A2A sense first runs: that sense uses whatever
 * key is in this machine's store, and makes one when none is known. The v1 key is copied there when it is the one others
 * know. `v1Config` reads this machine's v1 config, and is asked only when the key in the store doesn't settle it.
 * If only v2 could restore the published key, check for its copy before replacing the running job.
 * One kept off the keychain (`sense-a2a identity --keep-off-keychain`) is ouro-v2's own affair: its sense uses that and no other.
 */
export async function keepA2AIdentityForV2(
  agentName: string,
  agentRoot: string,
  homeDir: string,
  v1Config: () => Promise<RuntimeCredentialConfig>,
  requireV2Key: (did: string) => Promise<void>,
): Promise<{ copiedTo?: string; v1Config?: RuntimeCredentialConfig }> {
  if (fs.existsSync(path.join(homeDir, ".ouro-cli", "a2a", "identities", `${agentName}.identity`))) return {}
  const sodium = await ready()
  const slot = a2aKeySlot(agentName)
  const kept = slot.read()
  const keptDid = kept === null ? null : deriveIdentity(sodium, decodeSeed(kept)).did
  const published = readPublishedA2ADid(agentRoot)
  if (keptDid && published) {
    if (keptDid === published) return {}
    throw new Error(`${agentName} publishes ${published}, but ${slot.describe} keeps the key of ${keptDid}, so other agents would no longer know it. Nothing was changed. If ${published} is the one they know, delete that key; its own comes back from its vault.`)
  }
  const config = await v1Config()
  const seed = readStoredA2ASeed(config)
  const own = seed ? deriveIdentity(sodium, decodeSeed(seed)) : undefined
  if (!own || (published && published !== own.did)) {
    if (published) await requireV2Key(published)
    return { v1Config: config }
  }
  const copiedTo = await copyA2AIdentityForV2(agentName, own)
  return { v1Config: config, ...(keptDid ? {} : { copiedTo }) }
}

/**
 * Copies this agent's key from its vault to where v2's `sense-a2a --agent-name <agent>` looks, so the agent keeps its DID
 * when it moves to v2. The vault keeps its copy.
 */
export async function copyA2AIdentityForV2(agentName: string, identity: A2AIdentity): Promise<string> {
  const slot = a2aKeySlot(agentName)
  if (slot.kind !== "macos-keychain" && slot.kind !== "linux-secret-service") throw new Error(`v2 reads A2A keys from the macOS Keychain or a Linux Secret Service, and this machine has neither working. Nothing was copied.`)
  addToSlot(await ready(), slot, identity, `${agentName}'s vault`)
  return slot.describe
}
