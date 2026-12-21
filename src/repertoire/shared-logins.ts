/**
 * Logins a person shares with an agent from their own Bitwarden: they move a login into a
 * collection of an organization the agent's own Bitwarden account belongs to, and the agent reads
 * it here. Read-only: there is no way to write, edit, rotate or delete a shared login.
 *
 * The agent's Bitwarden account is configured by two items in its own Ouro vault:
 * `ops/bitwarden/<agent>` (username = account email, password = master password) and
 * `ops/bitwarden/<agent>/api-key` (username = client_id `user.<uuid>`, password = client_secret).
 * Only organization items are read, never the account's personal items.
 */

import * as crypto from "node:crypto"
import { emitNervesEvent } from "../nerves/runtime"
import { NativeVaultReader, type NativeVaultItem, type NativeVaultReaderDeps } from "./bitwarden-native"
import { getCredentialStore } from "./credential-access"

/** Bitwarden's US cloud, where agents' accounts live; its /identity and /api paths serve the reader. */
export const SHARED_LOGINS_SERVER_URL = "https://vault.bitwarden.com"

/** The agent's vault lacks the items that name its Bitwarden account; the message says which to add. */
export class SharedLoginsNotSetUpError extends Error {
  constructor(agentName: string, missing: string[]) {
    super([
      `Shared logins aren't set up for ${agentName}: its vault has no ${missing.join(" or ")}.`,
      `Save ops/bitwarden/${agentName} with credential_store (username = the agent's own Bitwarden account email, password = its master password)`,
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

/** Every login shared with the agent: names, hosts and usernames, never passwords. */
export async function listSharedLogins(agentName: string, deps?: NativeVaultReaderDeps): Promise<{ account: string; logins: SharedLoginSummary[] }> {
  const { reader, email } = await sharedLoginsReader(agentName, deps)
  const items = await reader.items()
  emitNervesEvent({ component: "repertoire", event: "repertoire.shared_logins_listed", message: "listed shared logins", meta: { agentName, count: items.length } })
  return { account: email, logins: items.filter((item) => item.login).map(summary) }
}

/**
 * The shared login whose name is `query` (any case), or else whose URI host is `query`'s host or
 * a subdomain of it ("github.com" finds https://github.com/login). `candidates` holds every match
 * when there is not exactly one.
 */
export async function findSharedLogin(agentName: string, query: string, deps?: NativeVaultReaderDeps): Promise<{ account: string; login?: SharedLogin; candidates: SharedLoginSummary[] }> {
  const { reader, email } = await sharedLoginsReader(agentName, deps)
  const logins = (await reader.items()).filter((item) => item.login)
  const wanted = query.trim().toLowerCase()
  const byName = logins.filter((item) => item.name.trim().toLowerCase() === wanted)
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
