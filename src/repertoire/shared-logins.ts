/**
 * Logins a person shares with an agent from their own Bitwarden: they move a login into a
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
import { NativeNoFido2Error, NativeVaultReader, type NativeCollection, type NativeFido2Credential, type NativeMember, type NativeVaultItem, type NativeVaultReaderDeps } from "./bitwarden-native"
import { getCredentialStore } from "./credential-access"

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
  hosts: string[]
  username?: string
}

export interface SharedLogin extends SharedLoginSummary {
  password?: string
  notes?: string
}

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

/** A login item's name, hosts and username; decryptSyncItems gives every login item a uri list. */
function summary(item: NativeVaultItem): SharedLoginSummary {
  const login = item.login!
  const hosts = [...new Set(login.uris!.map((entry) => hostOf(entry.uri)).filter((host): host is string => host !== undefined))]
  return { name: item.name, hosts, ...(login.username ? { username: login.username } : {}) }
}

/** An organization the agent's account belongs to, and its members, or why they can't be read. */
export interface SharingOrganization {
  name: string
  people: NativeMember[] | string
}

/** The name that tells two logins called the same apart: "GitHub (octo-person)". */
export function loginLabel(login: SharedLoginSummary): string {
  return login.username ? `${login.name} (${login.username})` : login.name
}

/** Every login shared with the agent (names, hosts and usernames, never passwords) and who shares them. */
export async function listSharedLogins(agentName: string, deps?: NativeVaultReaderDeps): Promise<{ account: string; organizations: SharingOrganization[]; logins: SharedLoginSummary[] }> {
  const { reader, email } = await sharedLoginsReader(agentName, deps)
  const items = await reader.items()
  const organizations = await Promise.all((await reader.organizations()).map(async ({ id, name }) => ({
    name,
    people: await reader.members(id).catch((error: Error) => `couldn't be read: ${error.message}`),
  })))
  emitNervesEvent({ component: "repertoire", event: "repertoire.shared_logins_listed", message: "listed shared logins", meta: { agentName, count: items.length } })
  return { account: email, organizations, logins: items.filter((item) => item.login).map(summary) }
}

/**
 * The shared login whose name or label is `query` (any case), or else whose URI host is `query`'s host or
 * a subdomain of it ("github.com" finds https://github.com/login). `candidates` holds every match
 * when there is not exactly one.
 */
export async function findSharedLogin(agentName: string, query: string, deps?: NativeVaultReaderDeps): Promise<{ account: string; login?: SharedLogin; candidates: SharedLoginSummary[] }> {
  const { reader, email } = await sharedLoginsReader(agentName, deps)
  const logins = (await reader.items()).filter((item) => item.login)
  const wanted = query.trim().toLowerCase()
  const byName = logins.filter((item) => [item.name.trim(), loginLabel(summary(item))].some((name) => name.toLowerCase() === wanted))
  const host = hostOf(wanted)
  const matches = byName.length > 0
    ? byName
    : host ? logins.filter((item) => summary(item).hosts.some((candidate) => candidate === host || candidate.endsWith(`.${host}`))) : []
  emitNervesEvent({ component: "repertoire", event: "repertoire.shared_login_lookup", message: "looked up a shared login", meta: { agentName, matches: matches.length } })
  if (matches.length !== 1) return { account: email, candidates: matches.map(summary) }
  const item = matches[0]!
  return {
    account: email,
    login: { ...summary(item), ...(item.login!.password ? { password: item.login!.password } : {}), ...(item.notes ? { notes: item.notes } : {}) },
    candidates: [],
  }
}

export interface SharedSecret {
  /** What the copy is called in the shared vault: `<agent>/<item>`, so no two agents share a name. */
  name: string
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
 * in the password slot; when that record holds a single secret, the copy is an ordinary login: that
 * secret, its username and address, and its other public fields as lines of the notes. A record with
 * several secrets stays whole, since none of them is the password.
 */
function asLogin(password: string, username: string, notes: string | null): { login: { username: string; password: string; notes: string | null }; uri?: string } {
  const whole = { login: { username, password, notes } }
  let record: { schemaVersion?: unknown; publicFields?: Record<string, string>; secretFields?: Record<string, string> } | null
  try {
    record = JSON.parse(password)
  } catch {
    return whole
  }
  const secrets = Object.values(record?.secretFields ?? {})
  if (record?.schemaVersion !== 1 || secrets.length !== 1) return whole
  const { username: recorded = "", url, ...others } = record.publicFields ?? {}
  const lines = [...(notes ? [notes] : []), ...Object.entries(others).map(([name, value]) => `${name}: ${value}`)]
  return {
    login: { username: username || recorded, password: secrets[0]!, notes: lines.length > 0 ? lines.join("\n") : null },
    ...(url ? { uri: url } : {}),
  }
}

/**
 * Copies an item of the agent's own vault to the collection it shares with its people. An item
 * already there with the same values is left alone; one that changed is updated in place. The copy
 * is read back from the server before this returns, and no value is ever returned or logged.
 */
export async function shareSecret(agentName: string, item: string, deps?: NativeVaultReaderDeps): Promise<SharedSecret> {
  const store = getCredentialStore(agentName)
  const meta = await store.get(item)
  if (!meta) throw new Error(`${agentName}'s vault has no item "${item}". Nothing was shared.`)
  const name = `${agentName}/${item}`
  const { login, uri } = asLogin(await store.getRawSecret(item, "password"), meta.username ?? "", meta.notes ?? null)
  const write = { name, ...login }
  const { reader, email } = await sharedLoginsReader(agentName, deps)
  reader.invalidate()
  const target = shareTarget(email, await reader.collections())
  const copies = async () => (await reader.items()).filter((entry) => entry.login && entry.name === name && entry.organizationId === target.organizationId)
  const same = (entry: NativeVaultItem) =>
    (entry.login!.username ?? "") === write.username && entry.login!.password === write.password && (entry.notes ?? "") === (write.notes ?? "")
  const before = await copies()
  if (before.length > 1) throw new Error(`"${target.organization}" has ${before.length} items called "${name}". Delete all but one, then share it again.`)
  const outcome = before.length === 0 ? "added" : same(before[0]!) ? "unchanged" : "updated"
  if (outcome !== "unchanged") {
    // An address already on the copy may be one a person gave it, so it stays.
    await reader.saveLogin(uri && !before[0]?.login!.uris!.length ? { ...write, uri } : write, before[0]?.id, target)
    const after = await copies()
    if (after.length !== 1 || !same(after[0]!)) throw new Error(`"${name}" was sent to "${target.organization}", but reading it back did not give the same values. Share it again.`)
  }
  emitNervesEvent({ component: "repertoire", event: "repertoire.secret_shared", message: "copied a secret to the shared vault", meta: { agentName, item, outcome } })
  return { name, organization: target.organization, collection: target.name, outcome }
}

/** A shared passkey ready for a virtual authenticator, with the counter handling its sign-in needs. */
export interface SharedPasskeySignIn {
  /** The agent's own Bitwarden account email, for the error messages that name it. */
  account: string
  /** The GitHub (or other site) username the passkey signs in as, from the shared login item. */
  username?: string
  /** The passkey as a DevTools virtual authenticator takes it; base64 fields, including the private key. */
  credential: { credentialId: string; rpId: string; privateKey: string; userHandle?: string; isResidentCredential: true }
  /** The counter stored right now, refused when 0 (the owner's own copy keeps none). */
  counter: number
  /**
   * The number to sign the next assertion with: a fresh read of the stored counter plus one, saved
   * to the server and read back before it returns, so a lost or refused save never signs. Call it
   * once before each passkey press; each press gets its own number.
   */
  next: () => Promise<number>
}

/** A server refusal that means the item changed since the read, so the save should start over. */
const COUNTER_CONFLICT = /counter update for .* failed: HTTP (?:400|409)/

/**
 * The one passkey a person shares with the agent for `rpId`, with a counter that climbs by one on
 * each use. Stops unless exactly one shared login carries a passkey for `rpId`, and refuses a
 * counter of 0 (the owner's own copy keeps none, so raising it would lock the owner out). The only
 * edit this module makes to a shared login. Logs no secret.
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
  const next = async (): Promise<number> => {
    let lastConflict = "unknown"
    for (let attempt = 0; attempt < 3; attempt++) {
      reader.invalidate()
      await reader.items()
      const current = await reader.fido2Credential(item.id, rpId)
      if (!Number.isInteger(current.counter) || current.counter < 1) throw new Error(`the shared passkey for ${rpId} now reads counter ${current.counter}; refusing to sign`)
      const raised = current.counter + 1
      try {
        await reader.updateFido2Counter(item.id, rpId, raised)
      } catch (error) {
        // A conflict means the item changed under us, so read again and retry; any other error is not ours to swallow.
        if (error instanceof Error && COUNTER_CONFLICT.test(error.message)) { lastConflict = error.message; continue }
        throw error
      }
      reader.invalidate()
      await reader.items()
      // Confirm the server kept exactly what we sent. A mismatch (including the owner signing in from their own copy
      // between our write and this read, which leaves a number above `raised`) is fail-safe: we throw and never press,
      // so the vault is never behind what GitHub saw.
      const after = await reader.fido2Credential(item.id, rpId)
      if (after.counter !== raised) throw new Error(`the shared passkey counter did not take (wanted ${raised}, found ${after.counter}); not signing`)
      emitNervesEvent({ component: "repertoire", event: "repertoire.shared_passkey_counter_raised", message: "raised a shared passkey counter", meta: { agentName, rpId } })
      return raised
    }
    throw new Error(`could not raise the shared passkey counter for ${rpId} after repeated conflicts; not signing (${lastConflict})`)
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
  }
}
