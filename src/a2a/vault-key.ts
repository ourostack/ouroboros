import { emitNervesEvent } from "../nerves/runtime"
import type { CredentialStore } from "../repertoire/credential-access"

/**
 * The copies of a v2 agent's A2A key in its vault, for a machine that lost the key: `sense-a2a` saves one on every start and reads
 * it back when its key store has none for the DID its bundle publishes. One item per DID, so saving a key never replaces another.
 * (v1 keeps its key in the vault already, in the machine's runtime config.)
 */
export const A2A_KEYS_PREFIX = "runtime/a2a-keys/"

const DID_KEY = /^did:key:(z6Mk[1-9A-HJ-NP-Za-km-z]{44})$/

export function a2aKeyItem(did: string): string {
  const key = DID_KEY.exec(did)?.[1]
  if (!key) throw Object.assign(new Error("--did takes the agent's did:key, as its a2a/public-identity.json names it."), { code: "usage" })
  return `${A2A_KEYS_PREFIX}${key}`
}

/** The DID and the item text for the key file `sense-a2a` hands over. Throws when it holds no key, or one that doesn't make the DID it names. */
async function parseKeyFile(text: string): Promise<{ did: string; saved: string }> {
  const refused = (why: string): Error => Object.assign(new Error(`${why}. Nothing was saved.`), { code: "a2a-key-unsupported" })
  let parsed: { did?: unknown; seed?: unknown } | null
  try {
    parsed = JSON.parse(text) as typeof parsed
  } catch {
    throw refused("What --save-from names is not an A2A key file")
  }
  const seed = typeof parsed?.seed === "string" ? Buffer.from(parsed.seed, "base64url") : Buffer.alloc(0)
  if (seed.length !== 32) throw refused("What --save-from names holds no 32-byte A2A key")
  // Loaded on use: every `ouro` command loads this module, and few need libsodium.
  const { ed25519PubToDidKey, ready } = await import("@ouro.bot/friends/a2a-client")
  const did = ed25519PubToDidKey((await ready()).crypto_sign_seed_keypair(new Uint8Array(seed)).publicKey)
  if (parsed!.did !== did) throw refused("The key file names a DID its key does not make, so it may be damaged")
  return { did, saved: JSON.stringify({ version: 1, did, seed: seed.toString("base64url") }) }
}

/** The key file text for `did`, or null when the vault has none. */
export async function readVaultA2AKey(store: CredentialStore, did: string): Promise<string | null> {
  const item = a2aKeyItem(did)
  return await store.get(item) === null ? null : store.getRawSecret(item, "password")
}

/** Saves the key in a key file, unless the vault has it. A DID names one key, so an item that is there is already right. */
export async function saveVaultA2AKey(store: CredentialStore, text: string): Promise<{ did: string; item: string; added: boolean }> {
  const { did, saved } = await parseKeyFile(text)
  const item = a2aKeyItem(did)
  if (await store.get(item) !== null && await store.getRawSecret(item, "password") === saved) return { did, item, added: false }
  await store.store(item, { password: saved, notes: `The A2A key for ${did}. sense-a2a saves it and gets it back when this agent's machine loses it.` })
  emitNervesEvent({ component: "channels", event: "channel.a2a_key_saved_to_vault", message: "saved a copy of the agent's A2A key in its vault", meta: { did } })
  return { did, item, added: true }
}
