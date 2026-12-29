/**
 * Reads an agent's Bitwarden/Vaultwarden vault over HTTPS with Node's own crypto, so a daemon
 * reading its runtime config and provider credentials never runs the `bw` CLI.
 *
 * Protocol (Bitwarden security whitepaper): prelogin for the KDF, PBKDF2-SHA256 master key,
 * a password-grant login with the master password hash, the user key unwrapped with the
 * HKDF-stretched master key, then /api/sync and AES-256-CBC + HMAC-SHA256 decryption of each item.
 * It also creates, updates and trashes login items (POST/PUT /api/ciphers), re-encrypting only the
 * name, notes and login and replaying every other encrypted field from the last sync unchanged.
 * Opt in to `organizations` to read only the items of the organizations the account belongs to
 * instead: each organization key is unwrapped with the account's RSA private key (RSA-OAEP), and
 * `apiKey` logs in with the account's personal API key, so new-device verification never stops it.
 * Anything this client does not handle (Argon2id, two-step login, other cipher types) raises
 * NativeVaultUnsupportedError so the caller can fall back to `bw`.
 */

import * as crypto from "node:crypto"
import * as http from "node:http"
import * as https from "node:https"
import * as os from "node:os"
import { emitNervesEvent } from "../nerves/runtime"
import { sharedVaultLogin } from "./vault-unlock"
import { deriveMasterKey, deriveMasterPasswordHash, deriveStretchedMasterKey } from "./vault-setup"

/** A decrypted vault item, in the shape `bw list items` prints. */
export interface NativeVaultItem {
  id: string
  name: string
  login?: { username?: string; password?: string; uris?: Array<{ uri: string }> }
  /** A card's or identity's kind, and the fields it has; set only on organization items. */
  details?: { kind: "card" | "identity"; fields: Record<string, string> }
  /** The custom fields a person sees under the login, hidden ones included; set only on organization items. */
  fields?: Array<{ name: string; value: string }>
  notes?: string | null
  revisionDate?: string
  /** Set only on organization items, which only an `organizations` read returns. */
  organizationId?: string
}

/** A collection of one of the account's organizations. */
export interface NativeCollection {
  id: string
  name: string
  organizationId: string
  organization: string
  readOnly: boolean
}

/** The vault uses something this reader does not implement; `bw` may still read it. */
export class NativeVaultUnsupportedError extends Error {
  constructor(reason: string) {
    super(`native vault reads do not support ${reason}`)
    this.name = "NativeVaultUnsupportedError"
  }
}

export interface VaultHttpRequest {
  method: "GET" | "POST" | "PUT"
  headers: Record<string, string>
  body?: string
}

export interface VaultHttpResponse {
  status: number
  body: string
}

export interface NativeVaultReaderDeps {
  request: (url: string, init: VaultHttpRequest) => Promise<VaultHttpResponse>
  now: () => number
  hostname: () => string
  platform: NodeJS.Platform
  /** Where this machine's processes share a login; left out, each reader logs in for itself. */
  sharedLogin?: (serverUrl: string, email: string, mode: "password" | "api-key") => ReturnType<typeof sharedVaultLogin>
}

const REQUEST_TIMEOUT_MS = 30_000

/** One request with node:http(s): global fetch would load undici, about 7 MB more per process. */
export async function nodeVaultRequest(url: string, init: VaultHttpRequest, timeoutMs = REQUEST_TIMEOUT_MS): Promise<VaultHttpResponse> {
  // Here, not at the top: `ouro --version` loads this file too, and never asks the vault anything.
  await import("../heart/connect-time")
  return await new Promise((resolve, reject) => {
    const client = url.startsWith("https:") ? https : http
    const request = client.request(url, { method: init.method, headers: init.headers, timeout: timeoutMs }, (response) => {
      const chunks: Buffer[] = []
      response.on("data", (chunk: Buffer) => chunks.push(chunk))
      response.on("end", () => resolve({ status: Number(response.statusCode), body: Buffer.concat(chunks).toString("utf8") }))
      response.on("error", reject)
    })
    // Set as an option because `request.setTimeout` waits for the connection, which Node's agent gives 5 s in all.
    request.on("timeout", () => request.destroy(Object.assign(new Error("request timed out"), { name: "TimeoutError" })))
    request.on("error", reject)
    request.end(init.body)
  })
}

const defaultDeps: NativeVaultReaderDeps = {
  request: (url, init) => nodeVaultRequest(url, init),
  now: () => Date.now(),
  hostname: () => os.hostname(),
  platform: process.platform,
  sharedLogin: (serverUrl, email, mode) => sharedVaultLogin({ serverUrl, email }, mode),
}

const KDF_PBKDF2 = 0
/** How long one sync answers reads before the next read syncs again. */
export const NATIVE_VAULT_ITEMS_FRESH_MS = 30_000
/** A rejected secret is not retried against the server for this long, as the bw path does. */
export const NATIVE_VAULT_LOGIN_FAILURE_RETRY_MS = 5 * 60_000
/** After "too many logins" (429), no login is tried for this long: Vaultwarden gives one login back a minute (LOGIN_RATELIMIT_SECONDS). */
export const NATIVE_VAULT_LOGIN_LIMIT_RETRY_MS = 60_000
const TOKEN_EXPIRY_MARGIN_MS = 60_000
/** Bitwarden's cloud refuses a login that does not name its client and version; Vaultwarden ignores them. */
const CLIENT_HEADERS = { "bitwarden-client-name": "cli", "bitwarden-client-version": "2026.3.0" }

type Json = Record<string, unknown>

/** Bitwarden answers some objects in PascalCase and Vaultwarden in camelCase; read either. */
function field(source: unknown, name: string): unknown {
  if (!source || typeof source !== "object") return undefined
  const record = source as Json
  return record[name] ?? record[name.charAt(0).toUpperCase() + name.slice(1)]
}

function stringField(source: unknown, name: string): string | undefined {
  const value = field(source, name)
  return typeof value === "string" ? value : undefined
}

function deviceType(platform: NodeJS.Platform): string {
  // Bitwarden's DeviceType: WindowsCLI 23, MacOsCLI 24, LinuxCLI 25.
  if (platform === "win32") return "23"
  if (platform === "darwin") return "24"
  return "25"
}

/** One stable device per agent and host, so the server does not see a new device on every start. */
function deviceIdentifier(email: string, serverUrl: string, hostname: string): string {
  const hex = crypto.createHash("sha256").update(`ouro-native-vault\n${email.toLowerCase()}\n${serverUrl}\n${hostname}`).digest("hex")
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-4${hex.slice(13, 16)}-8${hex.slice(17, 20)}-${hex.slice(20, 32)}`
}

/** Decrypt a type-2 cipher string ("2.<iv>|<ct>|<mac>") with a 64-byte key (32 enc + 32 mac). */
export function decryptCipherString(value: string, key: Buffer): Buffer {
  const dot = value.indexOf(".")
  const type = dot > 0 ? value.slice(0, dot) : ""
  if (type !== "2") throw new NativeVaultUnsupportedError(`cipher strings of type ${type || "unknown"}`)
  const parts = value.slice(dot + 1).split("|")
  if (parts.length !== 3) throw new Error("malformed cipher string")
  const [iv, ct, mac] = parts.map((part) => Buffer.from(part, "base64"))
  if (iv!.length !== 16 || mac!.length !== 32 || ct!.length === 0) throw new Error("malformed cipher string")
  const expected = crypto.createHmac("sha256", key.subarray(32, 64)).update(iv!).update(ct!).digest()
  if (!crypto.timingSafeEqual(expected, mac!)) throw new Error("cipher string failed its integrity check")
  const decipher = crypto.createDecipheriv("aes-256-cbc", key.subarray(0, 32), iv!)
  return Buffer.concat([decipher.update(ct!), decipher.final()])
}

/** Encrypt into a type-2 cipher string with a 64-byte key (32 enc + 32 mac). */
export function encryptCipherString(data: Buffer | string, key: Buffer): string {
  const iv = crypto.randomBytes(16)
  const cipher = crypto.createCipheriv("aes-256-cbc", key.subarray(0, 32), iv)
  const ct = Buffer.concat([cipher.update(typeof data === "string" ? Buffer.from(data, "utf8") : data), cipher.final()])
  const mac = crypto.createHmac("sha256", key.subarray(32, 64)).update(iv).update(ct).digest()
  return `2.${iv.toString("base64")}|${ct.toString("base64")}|${mac.toString("base64")}`
}

function decryptText(value: unknown, key: Buffer): string | undefined {
  return typeof value === "string" && value.length > 0 ? decryptCipherString(value, key).toString("utf8") : undefined
}

function decryptKey(value: string, key: Buffer, what: string): Buffer {
  const decrypted = decryptCipherString(value, key)
  if (decrypted.length !== 64) throw new NativeVaultUnsupportedError(`a ${decrypted.length}-byte ${what}`)
  return decrypted
}

/**
 * The 64-byte keys of the organizations in a sync's profile, by organization id. The account's
 * private key (a type-2 string under the user key) unwraps each organization key (type 4,
 * RSA-OAEP with SHA-1, or type 3 with SHA-256). An organization whose key is missing is left out.
 */
export function decryptOrganizationKeys(sync: unknown, userKey: Buffer): Map<string, Buffer> {
  const profile = field(sync, "profile")
  const organizations = field(profile, "organizations")
  const keys = new Map<string, Buffer>()
  if (!Array.isArray(organizations) || organizations.length === 0) return keys
  const protectedPrivateKey = stringField(profile, "privateKey")
  if (!protectedPrivateKey) throw new Error("vault sync returned organizations but no private key")
  const privateKey = crypto.createPrivateKey({ key: decryptCipherString(protectedPrivateKey, userKey), format: "der", type: "pkcs8" })
  for (const organization of organizations) {
    const id = stringField(organization, "id")
    const wrapped = stringField(organization, "key")
    if (!id || !wrapped) continue
    const dot = wrapped.indexOf(".")
    const type = dot > 0 ? wrapped.slice(0, dot) : ""
    if (type !== "4" && type !== "3") throw new NativeVaultUnsupportedError(`organization keys of type ${type || "unknown"}`)
    const orgKey = crypto.privateDecrypt(
      { key: privateKey, padding: crypto.constants.RSA_PKCS1_OAEP_PADDING, oaepHash: type === "4" ? "sha1" : "sha256" },
      Buffer.from(wrapped.slice(dot + 1), "base64"),
    )
    if (orgKey.length !== 64) throw new NativeVaultUnsupportedError(`a ${orgKey.length}-byte organization key`)
    keys.set(id, orgKey)
  }
  return keys
}

/**
 * Decrypt the non-deleted items of a sync response. By default only the personal items: items in
 * organizations are left out. With `organizations`, only the items of the account's organizations.
 */
export function decryptSyncItems(sync: unknown, userKey: Buffer, options: { organizations?: boolean } = {}): { items: NativeVaultItem[]; skipped: number; unreadable: number; raw: Map<string, Json> } {
  const ciphers = field(sync, "ciphers")
  if (!Array.isArray(ciphers)) throw new Error("vault sync returned no item list")
  const orgKeys = options.organizations ? decryptOrganizationKeys(sync, userKey) : null
  const items: NativeVaultItem[] = []
  const raw = new Map<string, Json>()
  let skipped = 0
  let unreadable = 0
  for (const cipher of ciphers) {
    const organizationId = stringField(cipher, "organizationId")
    const baseKey = orgKeys ? (organizationId ? orgKeys.get(organizationId) : undefined) : organizationId ? undefined : userKey
    if (!baseKey || field(cipher, "deletedDate")) {
      skipped += 1
      continue
    }
    try {
      const itemKeyString = stringField(cipher, "key")
      const key = itemKeyString ? decryptKey(itemKeyString, baseKey, "item key") : baseKey
      const login = field(cipher, "login")
      const uris = field(login, "uris")
      raw.set(String(field(cipher, "id")), cipher as Json)
      items.push({
        id: String(field(cipher, "id")),
        name: decryptText(field(cipher, "name"), key) ?? "",
        ...(login
          ? {
              login: {
                username: decryptText(field(login, "username"), key),
                password: decryptText(field(login, "password"), key),
                uris: Array.isArray(uris)
                  ? uris.map((entry) => decryptText(field(entry, "uri"), key)).filter((uri): uri is string => uri !== undefined).map((uri) => ({ uri }))
                  : [],
              },
            }
          : {}),
        ...(orgKeys ? { ...decryptDetails(cipher, key), fields: decryptFields(cipher, key) } : {}),
        notes: decryptText(field(cipher, "notes"), key) ?? null,
        revisionDate: stringField(cipher, "revisionDate"),
        ...(orgKeys ? { organizationId } : {}),
      })
    } catch (error) {
      if (error instanceof NativeVaultUnsupportedError) throw error
      unreadable += 1
    }
  }
  return { items, skipped, unreadable, raw }
}

/** The kinds of item read besides logins, and the fields Bitwarden keeps in each. */
const DETAIL_FIELDS = {
  card: ["cardholderName", "brand", "number", "expMonth", "expYear", "code"],
  identity: ["title", "firstName", "middleName", "lastName", "address1", "address2", "address3", "city", "state", "postalCode", "country", "company", "email", "phone", "ssn", "username", "passportNumber", "licenseNumber"],
}

function decryptDetails(cipher: unknown, key: Buffer): Pick<NativeVaultItem, "details"> {
  for (const kind of ["card", "identity"] as const) {
    const held = field(cipher, kind)
    if (!held) continue
    const fields = DETAIL_FIELDS[kind].map((name) => [name, decryptText(field(held, name), key)]).filter(([, value]) => value !== undefined)
    return { details: { kind, fields: Object.fromEntries(fields) as Record<string, string> } }
  }
  return {}
}

function decryptFields(cipher: unknown, key: Buffer): Array<{ name: string; value: string }> {
  const fields = field(cipher, "fields")
  return (Array.isArray(fields) ? fields : []).flatMap((entry) => {
    const name = decryptText(field(entry, "name"), key)
    return name === undefined ? [] : [{ name, value: decryptText(field(entry, "value"), key) ?? "" }]
  })
}

/** The collections in a sync whose organization key is known. */
function decryptCollections(sync: unknown, orgKeys: Map<string, Buffer>): NativeCollection[] {
  const collections = field(sync, "collections")
  const organizations = field(field(sync, "profile"), "organizations")
  if (!Array.isArray(collections) || !Array.isArray(organizations)) return []
  return collections.flatMap((collection): NativeCollection[] => {
    const organizationId = stringField(collection, "organizationId") ?? ""
    const key = orgKeys.get(organizationId)
    const id = stringField(collection, "id")
    if (!key || !id) return []
    const organization = organizations.find((entry) => stringField(entry, "id") === organizationId) as unknown
    return [{
      id,
      name: decryptText(field(collection, "name"), key) ?? "",
      organizationId,
      organization: stringField(organization, "name") ?? "",
      readOnly: field(collection, "readOnly") === true,
    }]
  })
}

/** A member of one of the account's organizations. */
export interface NativeMember {
  email: string
  name?: string
  /** Only a confirmed member can open what the organization shares. */
  membership: string
}

/** Bitwarden's OrganizationUserStatusType. */
const MEMBERSHIP: Record<string, string> = { "-1": "revoked", "0": "invited", "1": "accepted, waiting to be confirmed", "2": "confirmed" }

/** What a login leaves for the next process. The user key stays encrypted, so it opens nothing without the master password. */
interface SharedLogin {
  accessToken: string
  expiresAt: number
  protectedKey: string
  kdfIterations: number
}

interface NativeSession {
  accessToken: string
  expiresAt: number
  userKey: Buffer
  /** The account's id from the access token; writes need it, reads do not. */
  userId: string | null
}

/** A login item to write: the same fields `ouro`'s bw path writes. */
export interface NativeLoginWrite {
  name: string
  username: string
  password: string
  notes: string | null
  /** Left out, an update keeps the item's own addresses. */
  uri?: string
  /** Custom fields to set by name; an update keeps the item's others. */
  fields?: Array<{ name: string; value: string; hidden: boolean }>
}

/** The user id (`sub`) in a JWT access token, or null when the token is not a JWT. */
function tokenUserId(accessToken: string): string | null {
  try {
    const payload = JSON.parse(Buffer.from(accessToken.split(".")[1] ?? "", "base64url").toString("utf8")) as unknown
    const sub = field(payload, "sub")
    return typeof sub === "string" && sub.length > 0 ? sub : null
  } catch {
    return null
  }
}

/** The fields of an item that a write keeps as they are: still encrypted, so never decrypted here. */
const PRESERVED_CIPHER_FIELDS = ["folderId", "favorite", "reprompt", "fields", "passwordHistory"] as const

/** The one passkey on a login item, decrypted. Its private key stays in memory; never log or persist it. */
export interface NativeFido2Credential {
  /** The raw credential id, as WebAuthn uses it. */
  credentialId: Buffer
  rpId: string
  /** The account the passkey signs in as, when the item records one. */
  userHandle?: Buffer
  userName?: string
  /** The passkey's signature counter, 0 when the authenticator keeps none. */
  counter: number
  /** The private key in DER PKCS#8, for a virtual authenticator to sign with. A secret. */
  privateKeyPkcs8: Buffer
}

/** A login item carries no passkey for an rpId: a scan can skip it, where a count mismatch is an error. */
export class NativeNoFido2Error extends Error {
  constructor(where: string, rpId: string) {
    super(`${where} has no passkey for ${rpId}`)
    this.name = "NativeNoFido2Error"
  }
}

/** Replace `name` on `object` (any case the server used) with `value`, so no two keys differ only by case. */
function withField(object: Json, name: string, value: unknown): Json {
  const existingKey = Object.keys(object).find((key) => key.toLowerCase() === name.toLowerCase())
  return { ...object, [existingKey ?? name]: value }
}

/** The raw passkey of a login's `fido2Credentials` whose decrypted rpId is `rpId`; throws unless exactly one. */
function fido2CredentialsFor(login: unknown, key: Buffer, rpId: string, where: string): { credentials: Json[]; index: number } {
  const list = field(login, "fido2Credentials")
  const credentials = (Array.isArray(list) ? list : []).filter((entry): entry is Json => !!entry && typeof entry === "object")
  const indexes = credentials.map((entry, index) => (decryptText(field(entry, "rpId"), key) === rpId ? index : -1)).filter((index) => index >= 0)
  if (indexes.length === 0) throw new NativeNoFido2Error(where, rpId)
  if (indexes.length > 1) throw new Error(`${where} has ${indexes.length} passkeys for ${rpId}; expected exactly one`)
  return { credentials, index: indexes[0]! }
}

/** How a reader logs in and which items it reads. The default is the agent's own vault. */
export interface NativeVaultReaderOptions {
  /** Log in with the account's personal API key (client_credentials) instead of the master password hash. */
  apiKey?: { clientId: string; clientSecret: string }
  /** Read only the items of the account's organizations, never its personal items. */
  organizations?: boolean
  /** Refuse an incomplete item list rather than reporting an unreadable item as missing. */
  requireReadableItems?: boolean
}

export class NativeVaultReader {
  private readonly serverUrl: string
  private keys: { hash: string; stretched: Buffer; kdfIterations: number } | null = null
  private session: NativeSession | null = null
  private signingIn: Promise<NativeSession> | null = null
  /** Off once the server refuses a token, until a login replaces it. */
  private trustSharedLogin = true
  private cache: { items: NativeVaultItem[]; raw: Map<string, Json>; orgKeys: Map<string, Buffer>; collections: NativeCollection[]; organizations: Array<{ id: string; name: string }>; at: number } | null = null
  private loginFailure: { error: Error; until: number } | null = null

  constructor(
    serverUrl: string,
    private readonly email: string,
    private readonly masterPassword: string,
    private readonly deps: NativeVaultReaderDeps = defaultDeps,
    private readonly options: NativeVaultReaderOptions = {},
  ) {
    this.serverUrl = serverUrl.replace(/\/+$/, "")
  }

  /** Forget the synced items, so the next read syncs (after this process wrote to the vault). */
  invalidate(): void {
    this.cache = null
  }

  async items(): Promise<NativeVaultItem[]> {
    if (this.cache && this.deps.now() - this.cache.at < NATIVE_VAULT_ITEMS_FRESH_MS) return this.cache.items
    emitNervesEvent({
      component: "repertoire",
      event: "repertoire.native_vault_sync_start",
      message: "reading the vault natively",
      meta: { email: this.email, serverUrl: this.serverUrl },
    })
    let session = await this.ensureSession()
    let sync = await this.requestSync(session)
    if (sync === null) {
      // The token was revoked or expired early: one fresh login, then give up.
      this.refuse(session)
      session = await this.ensureSession()
      sync = await this.requestSync(session)
      if (sync === null) throw new Error("vault sync rejected a fresh access token (HTTP 401)")
    }
    const { items, skipped, unreadable, raw } = decryptSyncItems(sync, session.userKey, { organizations: this.options.organizations })
    if (this.options.requireReadableItems && unreadable !== 0) {
      throw new Error("vault sync did not return a readable item list")
    }
    const orgKeys = this.options.organizations ? decryptOrganizationKeys(sync, session.userKey) : new Map<string, Buffer>()
    const listed = field(field(sync, "profile"), "organizations")
    const organizations = (Array.isArray(listed) ? listed : []).map((entry) => ({ id: String(field(entry, "id")), name: stringField(entry, "name") ?? "" }))
    this.cache = { items, raw, orgKeys, collections: decryptCollections(sync, orgKeys), organizations, at: this.deps.now() }
    emitNervesEvent({
      component: "repertoire",
      event: "repertoire.native_vault_sync_end",
      message: "read the vault natively",
      meta: { email: this.email, items: items.length, skipped, unreadable },
    })
    return items
  }

  /** The collections of the account's organizations; none unless the reader reads organizations. */
  async collections(): Promise<NativeCollection[]> {
    await this.items()
    return this.cache!.collections
  }

  /** The organizations the account belongs to, whether or not it can see a collection in them. */
  async organizations(): Promise<Array<{ id: string; name: string }>> {
    await this.items()
    return this.cache!.organizations
  }

  /** Who belongs to an organization. Not every role may see its members. */
  async members(organizationId: string): Promise<NativeMember[]> {
    const answer = await this.withSession((session) => this.request(`/api/organizations/${encodeURIComponent(organizationId)}/users/mini-details`, {
      method: "GET",
      headers: { authorization: `Bearer ${session.accessToken}` },
    }))
    const data = field(readJson(answer), "data")
    if (!ok(answer) || !Array.isArray(data)) throw new Error(`HTTP ${answer.status}`)
    return data.map((entry) => ({
      email: stringField(entry, "email") ?? "",
      ...(stringField(entry, "name") ? { name: stringField(entry, "name") } : {}),
      membership: MEMBERSHIP[String(field(entry, "status"))] ?? "unknown",
    }))
  }

  /**
   * Create a login item, or update the item `existingId` names. A new item goes in `collection`
   * when one is given, otherwise among the account's own. An update needs that item in the latest sync (read items() first): it keeps the item's own key, folder, favorite, custom fields,
   * password history and other login data exactly as stored, and the server refuses it if the item
   * changed since that sync. Returns the item id. Does not retry, so a lost answer never writes twice.
   */
  async saveLogin(write: NativeLoginWrite, existingId?: string, collection?: NativeCollection): Promise<string> {
    const existing = existingId === undefined ? undefined : this.cache?.raw.get(existingId)
    if (existingId !== undefined && !existing) throw new Error(`vault item ${existingId} is not in the latest sync; read the vault before updating it`)
    const organizationId = existing ? stringField(existing, "organizationId") : collection?.organizationId
    const orgKey = organizationId ? this.cache?.orgKeys.get(organizationId) : undefined
    if (organizationId && !orgKey) throw new Error(`the key of organization ${organizationId} is not in the latest sync; read the vault before writing to it`)
    emitNervesEvent({
      component: "repertoire",
      event: "repertoire.native_vault_write_start",
      message: existingId ? "updating a vault item natively" : "creating a vault item natively",
      meta: { email: this.email, update: existingId !== undefined },
    })
    let keptFields = 0
    const answer = await this.withSession(async (session) => {
      if (!session.userId) throw new NativeVaultUnsupportedError("writes with an access token that names no user")
      const itemKeyString = existing ? stringField(existing, "key") : undefined
      const baseKey = orgKey ?? session.userKey
      const key = itemKeyString ? decryptKey(itemKeyString, baseKey, "item key") : baseKey
      const login = field(existing, "login")
      const held = field(existing, "fields")
      const kept = write.fields && Array.isArray(held) ? held.filter((entry) => !write.fields!.some(({ name }) => name === decryptText(field(entry, "name"), key))) : []
      keptFields = kept.length
      const body: Json = {
        ...(existing ? Object.fromEntries(PRESERVED_CIPHER_FIELDS.map((name) => [name, field(existing, name) ?? null])) : { folderId: null, favorite: false, reprompt: 0, fields: null, passwordHistory: null }),
        ...(write.fields ? {
          fields: [
            ...kept,
            ...write.fields.map(({ name, value, hidden }) => ({ type: hidden ? 1 : 0, name: encryptCipherString(name, key), value: encryptCipherString(value, key), linkedId: null })),
          ],
        } : {}),
        type: 1,
        organizationId: organizationId ?? null,
        key: itemKeyString ?? null,
        name: encryptCipherString(write.name, key),
        notes: write.notes === null ? null : encryptCipherString(write.notes, key),
        login: {
          ...(login && typeof login === "object" ? (login as Json) : {}),
          username: encryptCipherString(write.username, key),
          password: encryptCipherString(write.password, key),
          // Bitwarden's apps drop an address without its checksum from an item that has its own key.
          ...(write.uri === undefined ? {} : { uris: [{ uri: encryptCipherString(write.uri, key), uriChecksum: encryptCipherString(crypto.createHash("sha256").update(write.uri).digest("base64"), key), match: null }] }),
        },
        encryptedFor: session.userId,
        lastKnownRevisionDate: existing ? stringField(existing, "revisionDate") ?? null : null,
      }
      const create = collection ? "/api/ciphers/create" : "/api/ciphers"
      return this.request(existingId ? `/api/ciphers/${encodeURIComponent(existingId)}` : create, {
        method: existingId ? "PUT" : "POST",
        headers: { authorization: `Bearer ${session.accessToken}`, "content-type": "application/json" },
        body: JSON.stringify(collection && !existingId ? { cipher: body, collectionIds: [collection.id] } : body),
      })
    })
    this.cache = null
    if (!ok(answer)) {
      const failed = `vault ${existingId ? "update" : "create"} for ${this.email} failed`
      throw tooLong(failed, answer, write, keptFields) ?? new Error(`${failed}: HTTP ${answer.status}${serverMessage(answer)}`)
    }
    const id = stringField(readJson(answer), "id")
    if (!id) throw new Error(`vault ${existingId ? "update" : "create"} for ${this.email} returned no item id`)
    emitNervesEvent({
      component: "repertoire",
      event: "repertoire.native_vault_write_end",
      message: "wrote a vault item natively",
      meta: { email: this.email, update: existingId !== undefined },
    })
    return id
  }

  /**
   * The one passkey on the login item `itemId` whose rpId is `rpId`, decrypted. The item must be in
   * the latest sync (read items() first) and carry exactly one such passkey. The result holds the
   * private key; keep it in memory and never log it.
   */
  async fido2Credential(itemId: string, rpId: string): Promise<NativeFido2Credential> {
    const existing = this.cache?.raw.get(itemId)
    if (!existing) throw new Error(`vault item ${itemId} is not in the latest sync; read the vault before reading its passkey`)
    const session = await this.ensureSession()
    const key = this.itemKey(existing, session)
    const { credentials, index } = fido2CredentialsFor(field(existing, "login"), key, rpId, `vault item ${itemId}`)
    const cred = credentials[index]!
    const credentialIdText = decryptText(field(cred, "credentialId"), key)
    const keyValue = decryptText(field(cred, "keyValue"), key)
    if (!credentialIdText || !keyValue) throw new Error(`the passkey on vault item ${itemId} has no credential id or key`)
    const userHandle = decryptText(field(cred, "userHandle"), key)
    const counter = Number(decryptText(field(cred, "counter"), key) ?? "0")
    return {
      credentialId: credentialIdText.startsWith("b64.") ? Buffer.from(credentialIdText.slice(4), "base64url") : Buffer.from(credentialIdText.replace(/-/g, ""), "hex"),
      rpId,
      ...(userHandle ? { userHandle: Buffer.from(userHandle, "base64url") } : {}),
      ...(decryptText(field(cred, "userName"), key) ? { userName: decryptText(field(cred, "userName"), key) } : {}),
      counter: Number.isFinite(counter) ? counter : 0,
      privateKeyPkcs8: Buffer.from(keyValue, "base64url"),
    }
  }

  /** The raw (still-encrypted) cipher from the latest sync, deep-copied, so a caller can compare an item before and
   * after a write. Null when the item is not in the latest sync. Reads nothing from the server. */
  rawItem(itemId: string): Json | null {
    const existing = this.cache?.raw.get(itemId)
    return existing ? (structuredClone(existing) as Json) : null
  }

  /**
   * Raise the signature counter of the one passkey on login item `itemId` whose rpId is `rpId` to
   * `counter`, re-encrypting only that one field and sending every other stored value — name, notes,
   * username, password, the passkey's key and all its other fields, archivedDate — back exactly as
   * the server holds them. The item must be in the latest sync (read items() first); the server
   * refuses the write if it changed since, so invalidate() and read again on a conflict. Does not
   * retry, so a lost answer never writes twice. Logs no secret.
   */
  async updateFido2Counter(itemId: string, rpId: string, counter: number): Promise<void> {
    const existing = this.cache?.raw.get(itemId)
    if (!existing) throw new Error(`vault item ${itemId} is not in the latest sync; read the vault before updating it`)
    emitNervesEvent({
      component: "repertoire",
      event: "repertoire.native_vault_write_start",
      message: "updating a passkey counter natively",
      meta: { email: this.email, update: true },
    })
    const answer = await this.withSession(async (session) => {
      if (!session.userId) throw new NativeVaultUnsupportedError("writes with an access token that names no user")
      const key = this.itemKey(existing, session)
      const login = field(existing, "login")
      const { credentials, index } = fido2CredentialsFor(login, key, rpId, `vault item ${itemId}`)
      const nextCredentials = credentials.map((entry, at) => (at === index ? withField(entry, "counter", encryptCipherString(String(counter), key)) : entry))
      const body: Json = {
        ...Object.fromEntries(PRESERVED_CIPHER_FIELDS.map((name) => [name, field(existing, name) ?? null])),
        archivedDate: field(existing, "archivedDate") ?? null,
        type: 1,
        organizationId: stringField(existing, "organizationId") ?? null,
        key: stringField(existing, "key") ?? null,
        name: field(existing, "name") ?? null,
        notes: field(existing, "notes") ?? null,
        login: withField(login as Json, "fido2Credentials", nextCredentials), // an object: fido2CredentialsFor just read its passkey
        encryptedFor: session.userId,
        lastKnownRevisionDate: stringField(existing, "revisionDate") ?? null,
      }
      return this.request(`/api/ciphers/${encodeURIComponent(itemId)}`, {
        method: "PUT",
        headers: { authorization: `Bearer ${session.accessToken}`, "content-type": "application/json" },
        body: JSON.stringify(body),
      })
    })
    this.cache = null
    if (!ok(answer)) throw new Error(`vault counter update for ${this.email} failed: HTTP ${answer.status}${serverMessage(answer)}`)
    emitNervesEvent({
      component: "repertoire",
      event: "repertoire.native_vault_write_end",
      message: "updated a passkey counter natively",
      meta: { email: this.email, update: true },
    })
  }

  /** The key that decrypts and re-encrypts an item's own fields: its own item key wrapped under the
   * organization key (for a shared item) or the user key (for a personal one). An item reaches here only from
   * the last sync's `raw`, which holds an organization item only when its organization key decrypted, so that
   * key is always in `orgKeys`; a personal item has none and falls back to the user key. */
  private itemKey(existing: unknown, session: NativeSession): Buffer {
    const organizationId = stringField(existing, "organizationId")
    const orgKey = organizationId ? this.cache?.orgKeys.get(organizationId) : undefined
    const itemKeyString = stringField(existing, "key")
    const baseKey = orgKey ?? session.userKey
    return itemKeyString ? decryptKey(itemKeyString, baseKey, "item key") : baseKey
  }

  /** Move an item to the trash, as `bw delete item` does. */
  async deleteItem(id: string): Promise<void> {
    const answer = await this.withSession((session) => this.request(`/api/ciphers/${encodeURIComponent(id)}/delete`, {
      method: "PUT",
      headers: { authorization: `Bearer ${session.accessToken}` },
    }))
    this.cache = null
    if (!ok(answer)) throw new Error(`vault delete for ${this.email} failed: HTTP ${answer.status}${serverMessage(answer)}`)
  }

  /** Run one request with a session, logging in once more if the server rejects the access token. */
  private async withSession(send: (session: NativeSession) => Promise<VaultHttpResponse>): Promise<VaultHttpResponse> {
    const session = await this.ensureSession()
    const answer = await send(session)
    if (answer.status !== 401) return answer
    this.refuse(session)
    return send(await this.ensureSession())
  }

  /** The server refused this session's token, so neither it, the shared login it came from nor its key settings are used again. */
  private refuse(session: NativeSession): void {
    if (this.session !== session) return
    this.session = null
    this.keys = null
    this.trustSharedLogin = false
  }

  private async ensureSession(): Promise<NativeSession> {
    if (this.session && this.fresh(this.session)) return this.session
    this.signingIn ??= this.signIn().finally(() => { this.signingIn = null })
    return this.signingIn
  }

  private fresh(login: { expiresAt: number }): boolean {
    return this.deps.now() < login.expiresAt - TOKEN_EXPIRY_MARGIN_MS
  }

  /** Another process's login when there is a usable one, otherwise a new login, left for the next process. */
  private async signIn(): Promise<NativeSession> {
    const shared = this.trustSharedLogin ? await this.readSharedLogin() : null
    if (shared) return (this.session = shared)
    if (this.loginFailure && this.deps.now() < this.loginFailure.until) throw this.loginFailure.error
    this.loginFailure = null
    const { login, userKey } = await this.logIn()
    this.trustSharedLogin = true
    this.useSharedLogin("write", (store) => store.write(JSON.stringify(login)))
    return (this.session = { accessToken: login.accessToken, expiresAt: login.expiresAt, userKey, userId: tokenUserId(login.accessToken) })
  }

  private async readSharedLogin(): Promise<NativeSession | null> {
    const saved = this.useSharedLogin("read", (store) => store.read())
    if (!saved) return null
    try {
      const { accessToken, expiresAt, protectedKey, kdfIterations } = JSON.parse(saved) as SharedLogin
      if (!this.fresh({ expiresAt })) return null
      // A login made with another master password fails here, so a wrong or changed one still goes to the server.
      if (this.keys?.kdfIterations !== kdfIterations) this.keys = await this.deriveKeys(kdfIterations)
      return { accessToken, expiresAt, userKey: decryptKey(protectedKey, this.keys.stretched, "user key"), userId: tokenUserId(accessToken) }
    } catch {
      this.keys = null
      return null
    }
  }

  /** Sharing a login saves logins; a store that is closed to this process only means it makes its own. */
  private useSharedLogin<T>(doing: "read" | "write", use: (store: ReturnType<typeof sharedVaultLogin>) => T): T | null {
    if (!this.deps.sharedLogin) return null
    try {
      return use(this.deps.sharedLogin(this.serverUrl, this.email, this.options.apiKey ? "api-key" : "password"))
    } catch (error) {
      emitNervesEvent({
        level: "warn",
        component: "repertoire",
        event: "repertoire.vault_login_not_shared",
        message: "could not share a vault login with this machine's other processes",
        meta: { email: this.email, doing, reason: String(error) },
      })
      return null
    }
  }

  private async logIn(): Promise<{ login: SharedLogin; userKey: Buffer }> {
    const keys = this.keys ?? (this.keys = await this.deriveKeys(await this.kdfIterations()))
    const apiKey = this.options.apiKey
    const device = {
      deviceType: deviceType(this.deps.platform),
      deviceIdentifier: deviceIdentifier(this.email, this.serverUrl, this.deps.hostname()),
      deviceName: "ouro",
    }
    const body = new URLSearchParams(apiKey
      ? { grant_type: "client_credentials", scope: "api", client_id: apiKey.clientId, client_secret: apiKey.clientSecret, ...device }
      : { grant_type: "password", username: this.email, password: keys.hash, scope: "api offline_access", client_id: "cli", ...device })
    const response = await this.request("/identity/connect/token", {
      method: "POST",
      headers: {
        "content-type": "application/x-www-form-urlencoded",
        ...(apiKey ? {} : { "auth-email": Buffer.from(this.email).toString("base64url") }),
      },
      body: body.toString(),
    })
    const token = readJson(response)
    if (!ok(response)) {
      if (field(token, "twoFactorProviders") || field(token, "twoFactorProviders2")) throw new NativeVaultUnsupportedError("two-step login")
      const message = stringField(field(token, "errorModel"), "message") ?? stringField(token, "error_description") ?? stringField(token, "error") ?? ""
      if (/device/i.test(message)) throw new NativeVaultUnsupportedError("new-device verification")
      const error = apiKey && response.status === 400 && stringField(token, "error") === "invalid_client"
        ? new Error(`vault login for ${this.email} failed: the saved API key (client_id and client_secret) was rejected`)
        : response.status === 400 && (stringField(token, "error") === "invalid_grant" || /username or password is incorrect/i.test(message))
        ? new Error(`vault login for ${this.email} failed: username or password is incorrect (the saved vault unlock secret was rejected)`)
        : response.status === 429
        ? new Error(`vault login for ${this.email} failed: the vault server's login limit is used up (HTTP 429), and every machine on this network shares it. Try again after ${new Date(this.deps.now() + NATIVE_VAULT_LOGIN_LIMIT_RETRY_MS).toISOString()}`)
        : new Error(`vault login for ${this.email} failed: HTTP ${response.status}${message ? ` ${message}` : ""}`)
      if (response.status === 400) this.loginFailure = { error, until: this.deps.now() + NATIVE_VAULT_LOGIN_FAILURE_RETRY_MS }
      if (response.status === 429) this.loginFailure = { error, until: this.deps.now() + NATIVE_VAULT_LOGIN_LIMIT_RETRY_MS }
      throw error
    }
    const accessToken = stringField(token, "access_token")
    const protectedKey = stringField(token, "key")
    if (!accessToken || !protectedKey) throw new Error("vault login returned no access token or user key")
    const expiresIn = Number(field(token, "expires_in"))
    let userKey: Buffer
    try {
      userKey = decryptKey(protectedKey, keys.stretched, "user key")
    } catch (error) {
      // A password login proves the password first; an API-key login does not, so say which secret is wrong.
      if (!apiKey || error instanceof NativeVaultUnsupportedError) throw error
      throw new Error(`vault login for ${this.email} succeeded with the API key, but the saved master password does not decrypt the account's key`)
    }
    const expiresAt = this.deps.now() + (Number.isFinite(expiresIn) && expiresIn > 0 ? expiresIn : 3600) * 1000
    return { login: { accessToken, expiresAt, protectedKey, kdfIterations: keys.kdfIterations }, userKey }
  }

  private async kdfIterations(): Promise<number> {
    const response = await this.request("/identity/accounts/prelogin", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ email: this.email }),
    })
    if (!ok(response)) throw new Error(`vault prelogin for ${this.email} failed: HTTP ${response.status}`)
    const prelogin = readJson(response)
    const kdf = Number(field(prelogin, "kdf"))
    const iterations = Number(field(prelogin, "kdfIterations"))
    if (kdf !== KDF_PBKDF2) throw new NativeVaultUnsupportedError(`KDF ${Number.isFinite(kdf) ? kdf : "unknown"} (only PBKDF2-SHA256)`)
    if (!Number.isInteger(iterations) || iterations < 1) throw new Error("vault prelogin returned no KDF iteration count")
    return iterations
  }

  private async deriveKeys(kdfIterations: number): Promise<NonNullable<NativeVaultReader["keys"]>> {
    const masterKey = await deriveMasterKey(this.masterPassword, this.email, kdfIterations)
    return { hash: await deriveMasterPasswordHash(masterKey, this.masterPassword), stretched: deriveStretchedMasterKey(masterKey), kdfIterations }
  }

  /** The sync body, or null when the server rejected the access token. */
  private async requestSync(session: NativeSession): Promise<unknown | null> {
    const response = await this.request("/api/sync?excludeDomains=true", {
      method: "GET",
      headers: { authorization: `Bearer ${session.accessToken}` },
    })
    if (response.status === 401) return null
    if (!ok(response)) throw new Error(`vault sync for ${this.email} failed: HTTP ${response.status}`)
    return readJson(response)
  }

  private async request(pathname: string, init: VaultHttpRequest): Promise<VaultHttpResponse> {
    const endpoint = pathname.split("?")[0]
    try {
      return await this.deps.request(`${this.serverUrl}${pathname}`, { ...init, headers: { ...CLIENT_HEADERS, "device-type": deviceType(this.deps.platform), ...init.headers } })
    } catch (error) {
      // Worded so the store's transient-error check retries it.
      if (error instanceof Error && error.name === "TimeoutError") throw new Error(`vault request to ${endpoint} timed out`)
      const cause = error instanceof Error && error.cause instanceof Error ? `: ${reasonOf(error.cause)}` : ""
      throw new Error(`vault request to ${endpoint} failed: ${error instanceof Error ? reasonOf(error) : String(error)}${cause}`)
    }
  }
}

/** What went wrong. When no address connects, Node leaves the message empty and gives each address its own error. */
function reasonOf(error: Error): string {
  if (error.message || !(error instanceof AggregateError)) return error.message
  return error.errors.map((each: Error) => each.message).join("; ")
}

function readJson(response: VaultHttpResponse): Json {
  try {
    const parsed: unknown = JSON.parse(response.body)
    return parsed && typeof parsed === "object" ? (parsed as Json) : {}
  } catch {
    return {}
  }
}

const ok = (response: VaultHttpResponse): boolean => response.status >= 200 && response.status < 300

/** An encrypted value, which a server's explanation could repeat. */
const CIPHER_STRING = /\d\.[A-Za-z0-9+/=|]{16,}/g

/** The server's own explanation of a refused request, when it gave one: its message, then each field it refused and why. */
function serverMessage(response: VaultHttpResponse): string {
  const body = readJson(response)
  const message = stringField(field(body, "errorModel"), "message") ?? stringField(body, "message")
  const reasons = refusedFields(body).map(({ path, reason }) => (path ? `${path}: ${reason}` : reason)).filter((reason) => reason !== message)
  const said = [...(message ? [message] : []), ...reasons].join(" ")
  return said ? ` ${said.replace(CIPHER_STRING, "[encrypted value]")}` : ""
}

/** Bitwarden's `validationErrors`: which part of the request it refused, such as `Cipher.Login.Password`, and why. */
function refusedFields(body: Json): Array<{ path: string; reason: string }> {
  const refused = field(body, "validationErrors")
  if (!refused || typeof refused !== "object") return []
  return Object.entries(refused).flatMap(([path, reasons]) =>
    (Array.isArray(reasons) ? reasons : [reasons]).filter((reason): reason is string => typeof reason === "string").map((reason) => ({ path, reason })))
}

/** The most UTF-8 bytes whose type-2 cipher string is at most `limit` characters: see encryptCipherString. */
export function bytesThatFit(limit: number): number {
  // "2.", a 16-byte IV and a 32-byte MAC in base64, and two bars take 72 characters; AES-CBC pads by 1 to 16 bytes.
  const encrypted = Math.floor((limit - 72) / 4) * 3
  return Math.floor(encrypted / 16) * 16 - 1
}

/** The server refused a value for its length. The message names the field and both sizes, never the value. */
export class NativeVaultTooLongError extends Error {
  readonly bytes: number
  readonly fits: number
  readonly oneLine: boolean
  constructor(where: string, what: string, value: string, readonly secret: boolean, limit: number) {
    const bytes = Buffer.byteLength(value)
    const fits = bytesThatFit(limit)
    super(`${where}: ${what} is too long. It is ${bytes} bytes, and at most ${fits} fit (${limit} characters once encrypted).`)
    this.name = "NativeVaultTooLongError"
    this.bytes = bytes
    this.fits = fits
    this.oneLine = !/[\r\n]/.test(value)
  }
}

/** The value of `write` the server refused as too long, when that is why it refused. `kept` custom fields come before the written ones. */
function tooLong(where: string, response: VaultHttpResponse, write: NativeLoginWrite, kept: number): NativeVaultTooLongError | null {
  for (const { path, reason } of refusedFields(readJson(response))) {
    const limit = Number(/maximum encrypted value length of (\d+)/.exec(reason)?.[1])
    if (!limit) continue
    const at = /(?:^|\.)Fields\[(\d+)\]\.Value$/i.exec(path)
    const custom = at ? write.fields?.[Number(at[1]) - kept] : undefined
    const values: Record<string, { what: string; value: string | null; secret: boolean }> = {
      "login.password": { what: "the password", value: write.password, secret: true },
      notes: { what: "the notes text", value: write.notes, secret: false },
      "login.username": { what: "the username", value: write.username, secret: false },
      name: { what: "the item's name", value: write.name, secret: false },
    }
    const refused = custom ? { what: `the field "${custom.name}"`, ...custom, secret: custom.hidden } : values[path.toLowerCase().replace(/^ciphers?(?:\[\d+\])?\./, "")]
    if (refused?.value) return new NativeVaultTooLongError(where, refused.what, refused.value, refused.secret, limit)
  }
  return null
}

const sharedReaders = new Map<string, NativeVaultReader>()

/** One reader per vault account and secret in a process, so its stores share one login and one sync. */
export function sharedNativeVaultReader(serverUrl: string, email: string, masterPassword: string): NativeVaultReader {
  const key = crypto.createHash("sha256").update(`${serverUrl.replace(/\/+$/, "")}\n${email.toLowerCase()}\n${masterPassword}`).digest("hex")
  let reader = sharedReaders.get(key)
  if (!reader) {
    reader = new NativeVaultReader(serverUrl, email, masterPassword)
    sharedReaders.set(key, reader)
  }
  return reader
}
