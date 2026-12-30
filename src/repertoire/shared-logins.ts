/**
 * Logins, cards and identities a person shares with an agent from their own Bitwarden: they move one into a
 * collection of an organization the agent's own Bitwarden account belongs to, and the agent reads
 * it here. The other way, {@link shareSecret} copies an item of the agent's own vault there, so a
 * secret the agent holds has a second copy its people can reach. The one edit this makes to a login
 * a person shared is {@link sharedPasskeySignIn} raising that passkey's signature counter by one on
 * each use, the way Bitwarden's own app does, so the person's own copy keeps signing in.
 *
 * The agent's Bitwarden account is configured by two items in its own Ouro vault:
 * `ops/bitwarden/<agent>` (username = account email, password = master password) and
 * `ops/bitwarden/<agent>/api-key` (username = client_id `user.<uuid>`, password = client_secret).
 * Only organization items are read, never the account's personal items.
 */

import * as crypto from "node:crypto"
import { emitNervesEvent } from "../nerves/runtime"
import { NativeNoFido2Error, NativeVaultReader, NativeVaultTooLongError, bytesThatFit, type NativeCollection, type NativeFido2Credential, type NativeMember, type NativeVaultItem, type NativeVaultReaderDeps } from "./bitwarden-native"
import { getCredentialStore, givenWebsite, websiteUrl } from "./credential-access"

/** Bitwarden's US cloud, where agents' accounts live; its /identity and /api paths serve the reader. */
export const SHARED_LOGINS_SERVER_URL = "https://vault.bitwarden.com"

/** The agent's vault lacks the items that name its Bitwarden account; the message says which to add. */
export class SharedLoginsNotSetUpError extends Error {
  constructor(agentName: string, missing: string[]) {
    super([
      `Shared logins aren't set up for ${agentName}: its vault has no ${missing.join(" or ")}.`,
      `Save ops/bitwarden/${agentName} (username = the agent's own Bitwarden account email, password = its master password)`,
      `and ops/bitwarden/${agentName}/api-key (username = the account's API key client_id, user.<uuid>; password = its client_secret, from Bitwarden's Settings > Security > Keys).`,
    ].join(" "))
    this.name = "SharedLoginsNotSetUpError"
  }
}

export interface SharedLoginSummary {
  name: string
  kind: "login" | "card" | "identity"
  /** A login's sites. */
  hosts?: string[]
  username?: string
  /** A card's brand and the end of its number, the most a list may show of it. */
  brand?: string
  last4?: string
}

/** One item with its secrets: a login's password, or every field a card or identity has. */
export type SharedLogin = SharedLoginSummary & { password?: string; notes?: string } & Record<string, unknown>

const readers = new Map<string, NativeVaultReader>()

async function sharedLoginsReader(agentName: string, deps?: NativeVaultReaderDeps): Promise<{ reader: NativeVaultReader; email: string }> {
  const store = getCredentialStore(agentName)
  const accountItem = `ops/bitwarden/${agentName}`
  const apiKeyItem = `${accountItem}/api-key`
  const [account, apiKey] = await Promise.all([store.get(accountItem), store.get(apiKeyItem)])
  const missing = [...(account?.username ? [] : [accountItem]), ...(apiKey?.username ? [] : [apiKeyItem])]
  if (missing.length > 0) throw new SharedLoginsNotSetUpError(agentName, missing)
  const email = account!.username!
  const clientId = apiKey!.username!
  const [masterPassword, clientSecret] = await Promise.all([store.getRawSecret(accountItem, "password"), store.getRawSecret(apiKeyItem, "password")])
  const key = crypto.createHash("sha256").update([agentName, email.toLowerCase(), masterPassword, clientId, clientSecret].join("\n")).digest("hex")
  let reader = readers.get(key)
  if (!reader) {
    reader = new NativeVaultReader(SHARED_LOGINS_SERVER_URL, email, masterPassword, deps, { apiKey: { clientId, clientSecret }, organizations: true })
    readers.set(key, reader)
  }
  return { reader, email }
}

/** The host of a URI or bare domain, lowercased and without a leading "www.". */
function hostOf(value: string): string | undefined {
  try {
    return new URL(value.includes("://") ? value : `https://${value}`).hostname.toLowerCase().replace(/^www\./, "") || undefined
  } catch {
    return undefined
  }
}

/** What a list may show of an item: no secrets. decryptSyncItems gives every login item a uri list. */
function summary(item: NativeVaultItem): SharedLoginSummary {
  const { login } = item
  if (!login) {
    const { kind, fields: { brand, number = "" } } = item.details!
    const digits = number.replace(/[^0-9]/g, "")
    // A card number has at least 12 digits. In a shorter one, four could be most of it.
    return { name: item.name, kind, ...(brand ? { brand } : {}), ...(digits.length >= 12 ? { last4: digits.slice(-4) } : {}) }
  }
  const hosts = [...new Set(login.uris!.map((entry) => hostOf(entry.uri)).filter((host): host is string => host !== undefined))]
  return { name: item.name, kind: "login", hosts, ...(login.username ? { username: login.username } : {}) }
}

/** An organization the agent's account belongs to, and its members, or why they can't be read. */
export interface SharingOrganization {
  name: string
  people: NativeMember[] | string
}

/** What tells two items called the same apart: a login's username, a card's brand and last 4 digits, or else the kind. */
export function aboutShared({ kind, username, brand, last4 }: SharedLoginSummary): string {
  return kind === "login" ? username ?? "" : [brand, last4].filter(Boolean).join(" ") || kind
}

/** "GitHub (octo-person)", "Groceries (Visa 1111)", "Home (identity)". */
export function sharedLabel(item: SharedLoginSummary): string {
  const about = aboutShared(item)
  return about ? `${item.name} (${about})` : item.name
}

/** Every login, card and identity shared with the agent, without their secrets, and who shares them. */
export async function listSharedLogins(agentName: string, deps?: NativeVaultReaderDeps): Promise<{ account: string; organizations: SharingOrganization[]; items: SharedLoginSummary[] }> {
  const { reader, email } = await sharedLoginsReader(agentName, deps)
  const items = (await reader.items()).filter(isShared).map(summary)
  const organizations = await Promise.all((await reader.organizations()).map(async ({ id, name }) => ({
    name,
    people: await reader.members(id).catch((error: Error) => `couldn't be read: ${error.message}`),
  })))
  emitNervesEvent({ component: "repertoire", event: "repertoire.shared_logins_listed", message: "listed shared logins", meta: { agentName, count: items.length } })
  return { account: email, organizations, items }
}

/** The kinds an agent reads; a secure note or an SSH key is neither. */
function isShared(item: NativeVaultItem): boolean {
  return Boolean(item.login ?? item.details)
}

/**
 * The shared item whose name, label or source (`<agent>/<item>`) is `query` (any case), or else the login whose URI host is `query`'s host or
 * a subdomain of it ("github.com" finds https://github.com/login). `candidates` holds every match
 * when there is not exactly one.
 */
export async function findSharedLogin(agentName: string, query: string, deps?: NativeVaultReaderDeps): Promise<{ account: string; login?: SharedLogin; candidates: SharedLoginSummary[] }> {
  const { reader, email } = await sharedLoginsReader(agentName, deps)
  const shared = (await reader.items()).filter(isShared)
  const wanted = query.trim().toLowerCase()
  const byName = shared.filter((item) => [item.name.trim(), sharedLabel(summary(item)), sourceOf(item) ?? ""].some((name) => name.toLowerCase() === wanted))
  const host = hostOf(wanted)
  const matches = byName.length > 0
    ? byName
    : host ? shared.filter((item) => summary(item).hosts?.some((candidate) => candidate === host || candidate.endsWith(`.${host}`))) : []
  emitNervesEvent({ component: "repertoire", event: "repertoire.shared_login_lookup", message: "looked up a shared login", meta: { agentName, matches: matches.length } })
  if (matches.length !== 1) return { account: email, candidates: matches.map(summary) }
  const item = matches[0]!
  const fields = item.fields!.filter(({ name }) => name !== SOURCE_FIELD).map(({ name, value }) => [name, value])
  return {
    account: email,
    login: { ...summary(item), ...item.details?.fields, ...(item.login?.password ? { password: item.login.password } : {}), ...(item.notes ? { notes: item.notes } : {}), ...(fields.length > 0 ? { fields: Object.fromEntries(fields) } : {}) },
    candidates: [],
  }
}

/** The custom field on a copy that says which agent and item it came from, so a person may rename the copy. */
const SOURCE_FIELD = "Shared from"

function sourceOf(item: NativeVaultItem): string | undefined {
  return item.fields?.find(({ name }) => name === SOURCE_FIELD)?.value
}

export interface SharedSecret {
  /** What the copy is called in the shared vault. */
  name: string
  /** The site a password manager offers the copy on; a sign-in without one is never offered. */
  website?: string
  /** Which of the website and name asked for were not used, since the copy has a different one a person may have chosen. */
  kept?: string[]
  username?: string
  organization: string
  collection: string
  outcome: "added" | "updated" | "unchanged"
}

/** The one collection the agent can write to, or else the one called "agents". */
function shareTarget(account: string, collections: NativeCollection[]): NativeCollection {
  const writable = collections.filter((collection) => !collection.readOnly)
  const found = writable.length === 1 ? writable : writable.filter((collection) => collection.name.toLowerCase() === "agents")
  if (found.length === 1) return found[0]!
  const have = writable.map((collection) => `"${collection.name}" in "${collection.organization}"`).join(", ")
  throw new Error(have
    ? `${account} can write to several shared collections and not exactly one is called "agents": ${have}. Rename the one to use to "agents".`
    : `${account} can't write to any shared collection. An owner of the Bitwarden organization needs to give it "Can edit" on one.`)
}

/**
 * `password` as a person's app needs it. `ouro vault item set` keeps an item's fields as one JSON record
 * in the password slot. The copy is an ordinary login: the record's `password`, or its only secret; its
 * username and address; its other secrets as hidden fields; its other public fields as lines of the
 * notes. A record of several secrets, none called `password`, stays whole.
 */
function asLogin(password: string, username: string, notes: string | null): { username: string; password: string; notes: string | null; hidden: Record<string, string>; url?: string } {
  const whole = { username, password, notes, hidden: {} }
  let record: { schemaVersion?: unknown; publicFields?: Record<string, string>; secretFields?: Record<string, string> } | null
  try {
    record = JSON.parse(password)
  } catch {
    return whole
  }
  const secrets = record?.secretFields ?? {}
  const main = secrets.password !== undefined ? "password" : Object.keys(secrets)[0]
  if (record?.schemaVersion !== 1 || main === undefined || (main !== "password" && Object.keys(secrets).length > 1)) return whole
  const { [main]: secret, ...hidden } = secrets
  const { username: recorded = "", url, ...others } = record.publicFields ?? {}
  const lines = [...(notes ? [notes] : []), ...Object.entries(others).map(([name, value]) => `${name}: ${value}`)]
  return { username: username || recorded, password: secret!, notes: lines.length > 0 ? lines.join("\n") : null, hidden, ...(url ? { url } : {}) }
}

/** A name a person would give the site: `account.apple.com` is "Apple", `amazon.co.uk` is "Amazon". */
function titleOf(host: string): string {
  const labels = host.split(".").slice(0, -1)
  if (labels.length > 1 && /^(ac|co|com|gov|net|org)$/.test(labels.at(-1)!)) labels.pop()
  const word = labels.at(-1)!
  return /^\d/.test(word) ? host : word.charAt(0).toUpperCase() + word.slice(1)
}

/** 10,000 characters: Bitwarden's server as read 2026-12-27, the most it takes for an item's notes once encrypted, a secure note's included; documented in bitwarden/server's CipherRequestModel.cs */
const NOTES_LIMIT = 10_000

/** What was too long to share, and how to keep it with the agent's people anyway. */
function tooLongToShare(error: NativeVaultTooLongError, agentName: string, item: string): string {
  const said = `${error.message} Nothing was changed in Bitwarden.`
  if (!error.secret) return `${said} Shorten it in ${agentName}'s vault, then share it again.`
  const note = bytesThatFit(NOTES_LIMIT)
  // A new item, because `vault item set` replaces everything an item held. Its prompt takes one line a field.
  const quoted = (text: string) => `'${text.replaceAll("'", "'\\''")}'`
  const parts = quoted(`parts/${item}`)
  const fields = Array.from({ length: Math.ceil(error.bytes / error.fits) }, (_, index) => `--secret-field password${index === 0 ? "" : `-part-${index + 1}`}`)
  return [
    said,
    "If the secret has a shorter form, store that instead and share it again.",
    ...(error.oneLine ? [
      `Or give it to people in ${fields.length} parts, in an item of its own; the first command asks for each part:`,
      `ouro vault item set --agent ${agentName} --item ${parts} ${fields.join(" ")}`,
      `ouro vault share --agent ${agentName} --item ${parts} --why ${quoted(`Shared in parts because ${item} is too long for Bitwarden`)}`,
    ] : []),
    ...(error.bytes <= note ? [`Or a person can paste it into a secure note in Bitwarden, which holds up to ${note} bytes.`] : []),
  ].join("\n")
}

/**
 * Copies an item of the agent's own vault to the collection it shares with its people, as a login their
 * password manager offers on its website. A copy already there with the same values is left alone; one
 * that changed is updated in place. A name or website a person gave the copy stays. The copy is read
 * back from the server before this returns, and no value is ever returned or logged.
 */
export async function shareSecret(agentName: string, item: string, deps?: NativeVaultReaderDeps, given: { website?: string; name?: string } = {}): Promise<SharedSecret> {
  const website = givenWebsite(given.website)
  const store = getCredentialStore(agentName)
  const meta = await store.get(item)
  if (!meta) throw new Error(`${agentName}'s vault has no item "${item}". Nothing was shared.`)
  const source = `${agentName}/${item}`
  const { hidden, url, ...login } = asLogin(await store.getRawSecret(item, "password"), meta.username ?? "", meta.notes ?? null)
  const { reader, email } = await sharedLoginsReader(agentName, deps)
  reader.invalidate()
  const target = shareTarget(email, await reader.collections())
  const copies = async () => (await reader.items()).filter((entry) => entry.login && (sourceOf(entry) ?? entry.name) === source && entry.organizationId === target.organizationId)
  const before = await copies()
  if (before.length > 1) throw new Error(`"${target.organization}" has ${before.length} copies of "${source}". Delete all but one, then share it again.`)
  const held = before[0]?.login!.uris![0]?.uri
  const uri = held ?? website ?? websiteUrl(url ?? "") ?? meta.website
  const host = uri && hostOf(uri)
  const title = host?.includes(".") && login.username ? titleOf(host) : source
  // A name that isn't ours is a person's.
  const theirs = [undefined, source, title].includes(before[0]?.name) ? undefined : before[0]!.name
  const name = theirs ?? given.name ?? title
  const fields = [...Object.entries(hidden).map(([field, value]) => ({ name: field, value, hidden: true })), { name: SOURCE_FIELD, value: source, hidden: false }]
  const same = (entry: NativeVaultItem) =>
    entry.name === name && (entry.login!.username ?? "") === login.username && entry.login!.password === login.password && (entry.notes ?? "") === (login.notes ?? "")
    && (!uri || entry.login!.uris!.length > 0) && fields.every((want) => entry.fields!.some((has) => has.name === want.name && has.value === want.value))
  const outcome = before.length === 0 ? "added" : same(before[0]!) ? "unchanged" : "updated"
  if (outcome !== "unchanged") {
    await reader.saveLogin({ name, ...login, fields, ...(uri && !held ? { uri } : {}) }, before[0]?.id, target)
      .catch((error: unknown) => { throw error instanceof NativeVaultTooLongError ? new Error(tooLongToShare(error, agentName, item)) : error })
    const after = await copies()
    if (after.length !== 1 || !same(after[0]!)) throw new Error(`"${name}" was sent to "${target.organization}", but reading it back did not give the same values. Share it again.`)
  }
  emitNervesEvent({ component: "repertoire", event: "repertoire.secret_shared", message: "copied a secret to the shared vault", meta: { agentName, item, outcome } })
  const kept = [...(website && held && hostOf(website) !== host ? ["website"] : []), ...(given.name && name !== given.name ? ["name"] : [])]
  return { name, ...(uri ? { website: host ?? uri } : {}), ...(kept.length > 0 ? { kept } : {}), ...(login.username ? { username: login.username } : {}), organization: target.organization, collection: target.name, outcome }
}

/** A shared passkey ready for a virtual authenticator, with the counter handling its sign-in needs. */
export interface SharedPasskeySignIn {
  /** The agent's own Bitwarden account email, for the error messages that name it. */
  account: string
  /** The GitHub (or other site) username the passkey signs in as, from the shared login item. */
  username?: string
  /** The passkey as a DevTools virtual authenticator takes it; base64 fields, including the private key. */
  credential: { credentialId: string; rpId: string; privateKey: string; userHandle?: string; isResidentCredential: true }
  /** The counter stored right now, refused when below 1 (the owner's own copy counts from there). */
  counter: number
  /**
   * The number to sign the next assertion with: one more than the greater of the freshly-read stored
   * counter and `observed` (the count the authenticator has already reached this session), saved to
   * the server and the whole item read back before it returns, so a lost, refused or lossy save never
   * signs. Call it once before each press, passing the authenticator's current count so a stray extra
   * assertion since the last call is caught up rather than skipped.
   */
  next: (observed?: number) => Promise<number>
  /**
   * Raise the stored counter to `observed` if the authenticator has gone past it — called before the
   * browser closes (even on failure) so the vault is never left behind a number GitHub already saw.
   * A no-op when the vault already holds `observed` or more.
   */
  settle: (observed: number) => Promise<void>
}

/** A server refusal that means the item changed since the read, so the save should start over. */
const COUNTER_CONFLICT = /counter update for .* failed: HTTP (?:400|409)/

/** The server's own stamps and the write-only request metadata, which a legitimate counter write changes; matched
 * case-insensitively so a PascalCase sync (which `field()` tolerates elsewhere) is normalized the same way. */
const VOLATILE_CIPHER_KEYS = new Set(["revisiondate", "creationdate", "encryptedfor", "lastknownrevisiondate"])

/** A canonical string of a cipher with the fields a counter write legitimately changes removed, so two can be compared
 * for "only the counter moved". Lower-cases every key (so camelCase and PascalCase compare equal, as the reader
 * tolerates both), drops the volatile stamps and any null/undefined entry at every depth, and blanks any `counter`
 * field — the one value this write means to change. A dropped or altered *present* value still shows as a difference.
 * The top-level `data` is the server's stored record as JSON text, which it rebuilds on every write with the new
 * counter inside, so it is parsed and compared the same way. Text that isn't a JSON object is compared as it is. */
function itemShapeWithoutCounter(cipher: Record<string, unknown> | null): string {
  if (!cipher) return "∅"
  const canon = (value: unknown): unknown => {
    if (Array.isArray(value)) return value.map(canon)
    if (value && typeof value === "object") {
      const obj = value as Record<string, unknown>
      const out: Record<string, unknown> = {}
      for (const key of Object.keys(obj).sort()) {
        const low = key.toLowerCase()
        if (VOLATILE_CIPHER_KEYS.has(low) || obj[key] === null || obj[key] === undefined) continue
        out[low] = low === "counter" ? "<counter>" : canon(obj[key])
      }
      return out
    }
    return value
  }
  const opened = Object.entries(cipher).map(([key, value]) => [key, key.toLowerCase() === "data" ? parsedRecord(value) : value])
  return JSON.stringify(canon(Object.fromEntries(opened)))
}

/** `value` parsed when it is the text of a JSON object, otherwise `value` itself. */
function parsedRecord(value: unknown): unknown {
  if (typeof value !== "string") return value
  try {
    const parsed: unknown = JSON.parse(value)
    return parsed && typeof parsed === "object" && !Array.isArray(parsed) ? parsed : value
  } catch {
    return value
  }
}

/**
 * The one passkey a person shares with the agent for `rpId`, with a counter kept in step on each use.
 * Stops unless exactly one shared login carries a passkey for `rpId`, and refuses a counter below 1
 * (the owner's own copy counts from there, so raising it would lock the owner out). The counter save
 * is the only edit this module makes to a shared login, and it reads the whole item back to confirm
 * nothing else changed. Logs no secret.
 */
export async function sharedPasskeySignIn(agentName: string, rpId: string, deps?: NativeVaultReaderDeps): Promise<SharedPasskeySignIn> {
  const { reader, email } = await sharedLoginsReader(agentName, deps)
  reader.invalidate()
  const items = (await reader.items()).filter((item) => item.login)
  const found: Array<{ item: NativeVaultItem; cred: NativeFido2Credential }> = []
  for (const item of items) {
    try {
      found.push({ item, cred: await reader.fido2Credential(item.id, rpId) })
    } catch (error) {
      if (!(error instanceof NativeNoFido2Error)) throw error
    }
  }
  if (found.length !== 1) throw new Error(`${email} shares ${found.length} passkeys for ${rpId}; expected exactly one`)
  const { item, cred } = found[0]!
  if (!Number.isInteger(cred.counter) || cred.counter < 1) {
    throw new Error(`the shared passkey for ${rpId} has counter ${cred.counter}; the owner's own copy counts from there, so raising it could lock the owner out — refusing`)
  }
  emitNervesEvent({ component: "repertoire", event: "repertoire.shared_passkey_resolved", message: "resolved a shared passkey", meta: { agentName, rpId } })
  // Save `value` to the counter, then re-read the whole item and confirm only the counter (and the server's revision
  // date) changed, and that the counter took. Expects the caller to have just synced, so rawItem() is fresh.
  const saveVerified = async (value: number): Promise<void> => {
    const before = reader.rawItem(item.id)
    await reader.updateFido2Counter(item.id, rpId, value)
    reader.invalidate()
    await reader.items()
    const after = reader.rawItem(item.id)
    if (itemShapeWithoutCounter(before) !== itemShapeWithoutCounter(after)) {
      throw new Error(`the shared passkey for ${rpId} changed in more than its counter when saved; not signing`)
    }
    const check = await reader.fido2Credential(item.id, rpId)
    if (check.counter !== value) throw new Error(`the shared passkey counter did not take (wanted ${value}, found ${check.counter}); not signing`)
  }
  // Read the counter fresh, work out the value to save from it (null to skip — the vault already holds enough), and
  // save it with the whole-item read-back, retrying only a conflict (the item changed under us) up to three times.
  // Refuses a stored counter below 1 at read time. Used by both next() and settle() so neither can leave the vault
  // behind the count GitHub has seen.
  const saveWithRetry = async (compute: (current: number) => number | null): Promise<number | null> => {
    let lastConflict = "unknown"
    for (let attempt = 0; attempt < 3; attempt++) {
      reader.invalidate()
      await reader.items()
      const current = await reader.fido2Credential(item.id, rpId)
      if (!Number.isInteger(current.counter) || current.counter < 1) throw new Error(`the shared passkey for ${rpId} now reads counter ${current.counter}; refusing to sign`)
      const value = compute(current.counter)
      if (value === null) return null
      try {
        await saveVerified(value)
      } catch (error) {
        // A conflict means the item changed under us, so read again and retry; any other error is not ours to swallow.
        if (error instanceof Error && COUNTER_CONFLICT.test(error.message)) { lastConflict = error.message; continue }
        throw error
      }
      return value
    }
    throw new Error(`could not raise the shared passkey counter for ${rpId} after repeated conflicts; not signing (${lastConflict})`)
  }
  const next = async (observed = 0): Promise<number> => {
    // One past the higher of the stored count and what the authenticator has already reached, so a stray assertion
    // since the last call is caught up rather than signed over.
    const raised = await saveWithRetry((current) => Math.max(current, Number.isInteger(observed) ? observed : 0) + 1)
    emitNervesEvent({ component: "repertoire", event: "repertoire.shared_passkey_counter_raised", message: "raised a shared passkey counter", meta: { agentName, rpId } })
    return raised! // compute never returns null, so a non-conflict outcome is always a number
  }
  const settle = async (observed: number): Promise<void> => {
    if (!Number.isInteger(observed)) return
    // Save the authenticator's final count only when it is past the vault's, with the same conflict retry as next(),
    // so a stray assertion that advanced the key is never left unrecorded and the owner's copy is never stranded.
    const saved = await saveWithRetry((current) => (observed <= current ? null : observed))
    if (saved !== null) emitNervesEvent({ component: "repertoire", event: "repertoire.shared_passkey_counter_settled", message: "settled a shared passkey counter", meta: { agentName, rpId } })
  }
  return {
    account: email,
    ...(item.login!.username ? { username: item.login!.username } : {}),
    credential: {
      credentialId: cred.credentialId.toString("base64"),
      rpId: cred.rpId,
      privateKey: cred.privateKeyPkcs8.toString("base64"),
      ...(cred.userHandle ? { userHandle: cred.userHandle.toString("base64") } : {}),
      isResidentCredential: true,
    },
    counter: cred.counter,
    next,
    settle,
  }
}
