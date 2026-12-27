/**
 * A synthetic Bitwarden account in one organization, for the shared-logins tests: a user key, an
 * RSA key pair whose private key is wrapped by the user key, an organization key wrapped with
 * RSA-OAEP-SHA1, and a fake server that answers prelogin, API-key login, sync and item writes.
 * Every key and secret here is generated; no real account is ever used.
 */
import * as crypto from "node:crypto"
import { deriveMasterKey, deriveStretchedMasterKey } from "../../../repertoire/vault-setup"
import type { NativeVaultReaderDeps, VaultHttpRequest } from "../../../repertoire/bitwarden-native"

export const ACCOUNT_EMAIL = "agent-bw@example.test"
export const MASTER_PASSWORD = "synthetic master password"
export const CLIENT_ID = "user.00000000-0000-4000-8000-000000000001"
export const CLIENT_SECRET = "synthetic-client-secret"
export const ORG_ID = "org-1"
const ITERATIONS = 1000
/** Writes name the account from the token's `sub`. */
const ACCESS_TOKEN = `h.${Buffer.from(JSON.stringify({ sub: "synthetic-user" })).toString("base64url")}.s`

export function encrypt(data: Buffer | string, key: Buffer): string {
  const iv = crypto.randomBytes(16)
  const cipher = crypto.createCipheriv("aes-256-cbc", key.subarray(0, 32), iv)
  const ct = Buffer.concat([cipher.update(typeof data === "string" ? Buffer.from(data, "utf8") : data), cipher.final()])
  const mac = crypto.createHmac("sha256", key.subarray(32, 64)).update(iv).update(ct).digest()
  return `2.${iv.toString("base64")}|${ct.toString("base64")}|${mac.toString("base64")}`
}

const rsa = crypto.generateKeyPairSync("rsa", { modulusLength: 2048 })

export function wrapForAccount(orgKey: Buffer, oaepHash: "sha1" | "sha256" = "sha1"): string {
  const type = oaepHash === "sha1" ? "4" : "3"
  return `${type}.${crypto.publicEncrypt({ key: rsa.publicKey, padding: crypto.constants.RSA_PKCS1_OAEP_PADDING, oaepHash }, orgKey).toString("base64")}`
}

export interface SyntheticAccount {
  userKey: Buffer
  orgKey: Buffer
  stretched: Buffer
  sync: { profile: unknown; ciphers: unknown[]; collections?: unknown[] }
}

/** The account: one personal login, two organization logins (one with its own item key), one trashed. */
export async function syntheticAccount(): Promise<SyntheticAccount> {
  const masterKey = await deriveMasterKey(MASTER_PASSWORD, ACCOUNT_EMAIL, ITERATIONS)
  const stretched = deriveStretchedMasterKey(masterKey)
  const userKey = crypto.randomBytes(64)
  const orgKey = crypto.randomBytes(64)
  const itemKey = crypto.randomBytes(64)
  const privateKeyDer = rsa.privateKey.export({ format: "der", type: "pkcs8" })
  return {
    userKey,
    orgKey,
    stretched,
    sync: {
      profile: {
        privateKey: encrypt(privateKeyDer, userKey),
        organizations: [{ id: ORG_ID, key: wrapForAccount(orgKey) }, { id: "org-pending" }],
      },
      ciphers: [
        { id: "p1", type: 1, name: encrypt("ops/bitwarden/agent", userKey), login: { username: encrypt("personal-user", userKey), password: encrypt("personal-secret", userKey), uris: [{ uri: encrypt("https://github.com", userKey) }] } },
        { id: "o1", type: 1, organizationId: ORG_ID, name: encrypt("GitHub", orgKey), notes: encrypt("recovery in drawer", orgKey), login: { username: encrypt("octo-person", orgKey), password: encrypt("gh-secret", orgKey), uris: [{ uri: encrypt("https://github.com/login", orgKey) }] } },
        { id: "o2", type: 1, organizationId: ORG_ID, key: encrypt(itemKey, orgKey), name: encrypt("npm", itemKey), login: { username: encrypt("npm-person", itemKey), password: encrypt("npm-secret", itemKey), uris: [{ uri: encrypt("https://www.npmjs.com/login", itemKey) }] } },
        { id: "o3", type: 1, organizationId: ORG_ID, deletedDate: "2026-12-01T00:00:00Z", name: encrypt("trashed", orgKey) },
        { id: "o4", type: 1, organizationId: "org-unknown", name: encrypt("other org", orgKey) },
      ],
    },
  }
}

export interface FakeBitwarden {
  deps: NativeVaultReaderDeps
  calls: Array<{ url: string; init: VaultHttpRequest }>
}

/** A fake Bitwarden that accepts only the synthetic API key and answers sync with `sync` (or the account's). */
export function fakeBitwarden(account: SyntheticAccount, options: { sync?: unknown; members?: unknown; tokenKey?: string; dropWrites?: boolean; refuseWrites?: Record<string, string[]> } = {}): FakeBitwarden {
  const calls: FakeBitwarden["calls"] = []
  const json = (status: number, body: unknown) => ({ status, body: JSON.stringify(body) })
  return {
    calls,
    deps: {
      now: () => 1_000_000,
      hostname: () => "host-a",
      platform: "darwin",
      request: async (url, init) => {
        calls.push({ url, init })
        const pathname = new URL(url).pathname
        if (pathname === "/identity/accounts/prelogin") return json(200, { kdf: 0, kdfIterations: ITERATIONS })
        if (pathname === "/identity/connect/token") {
          const form = new URLSearchParams(init.body)
          if (form.get("grant_type") !== "client_credentials" || form.get("client_id") !== CLIENT_ID || form.get("client_secret") !== CLIENT_SECRET) {
            return json(400, { error: "invalid_client" })
          }
          return json(200, { access_token: ACCESS_TOKEN, expires_in: 3600, Key: options.tokenKey ?? encrypt(account.userKey, account.stretched) })
        }
        if (pathname === "/api/sync") return json(200, options.sync ?? account.sync)
        if (pathname === `/api/organizations/${ORG_ID}/users/mini-details`) return json(options.members ? 200 : 403, options.members ?? {})
        if (options.refuseWrites && pathname.startsWith("/api/ciphers")) return json(400, { message: "The model state is invalid.", validationErrors: options.refuseWrites })
        const save = (id: string, cipher: object) => {
          if (options.dropWrites) return
          const ciphers = account.sync.ciphers as Array<{ id: string }>
          account.sync.ciphers = [...ciphers.filter((entry) => entry.id !== id), { ...ciphers.find((entry) => entry.id === id), ...cipher, id }]
        }
        const body = init.body ? JSON.parse(init.body) as Record<string, unknown> : {}
        if (init.method === "POST" && pathname === "/api/ciphers/create") {
          const id = `created-${account.sync.ciphers.length}`
          save(id, body.cipher as object)
          return json(200, { id })
        }
        if (init.method === "PUT" && pathname.startsWith("/api/ciphers/")) {
          const id = pathname.slice("/api/ciphers/".length)
          save(id, body)
          return json(200, { id })
        }
        return json(404, {})
      },
    },
  }
}
