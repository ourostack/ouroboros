/**
 * Logins a person shares with an agent from their own Bitwarden: they move a login into a
 * collection of an organization the agent's own Bitwarden account belongs to, and the agent reads
 * it here. The other way, {@link shareSecret} copies an item of the agent's own vault there, so a
 * secret the agent holds has a second copy its people can reach. Nothing here edits or deletes a
 * login a person shared.
 *
 * The agent's Bitwarden account is configured by two items in its own Ouro vault:
 * `ops/bitwarden/<agent>` (username = account email, password = master password) and
 * `ops/bitwarden/<agent>/api-key` (username = client_id `user.<uuid>`, password = client_secret).
 * Only organization items are read, never the account's personal items.
 */

import * as crypto from "node:crypto"
import { emitNervesEvent } from "../nerves/runtime"
import { NativeVaultReader, type NativeCollection, type NativeMember, type NativeVaultItem, type NativeVaultReaderDeps } from "./bitwarden-native"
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

/** What can go wrong reading a shared login, for the cards of both doors to it. */
export const SHARED_LOGIN_ERRORS = [
  { code: "shared-logins-not-set-up", means: "The agent's vault lacks the items that name its own Bitwarden account; the text names which.", fix: "Save the items the text names with credential_store if you hold their values and have that tool; otherwise ask the person to add them to your vault." },
  { code: "shared-login-not-found", means: "No shared login has that name or host; the text lists what is shared.", fix: "Retry with a name or host from the list, or ask the person to share the login you need." },
  { code: "shared-login-ambiguous", means: "Several shared logins match that host; the text names them.", fix: "Ask again with one exact name from the text." },
  { code: "shared-logins-read-failed", means: "The agent's Bitwarden account couldn't be read; the text gives the reason, such as a rejected API key or master password.", fix: "Retry once if it was a network error; if a saved secret was rejected, ask the person for the current value of the ops/bitwarden item it names." },
]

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
 * Copies an item of the agent's own vault to the collection it shares with its people. An item
 * already there with the same values is left alone; one that changed is updated in place. The copy
 * is read back from the server before this returns, and no value is ever returned or logged.
 */
export async function shareSecret(agentName: string, item: string, deps?: NativeVaultReaderDeps): Promise<SharedSecret> {
  const store = getCredentialStore(agentName)
  const meta = await store.get(item)
  if (!meta) throw new Error(`${agentName}'s vault has no item "${item}". Nothing was shared.`)
  const name = `${agentName}/${item}`
  const write = { name, username: meta.username ?? "", password: await store.getRawSecret(item, "password"), notes: meta.notes ?? null }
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
    await reader.saveLogin(write, before[0]?.id, target)
    const after = await copies()
    if (after.length !== 1 || !same(after[0]!)) throw new Error(`"${name}" was sent to "${target.organization}", but reading it back did not give the same values. Share it again.`)
  }
  emitNervesEvent({ component: "repertoire", event: "repertoire.secret_shared", message: "copied a secret to the shared vault", meta: { agentName, item, outcome } })
  return { name, organization: target.organization, collection: target.name, outcome }
}
