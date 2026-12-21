import { beforeEach, describe, expect, it, vi } from "vitest"

const vaultItems = vi.hoisted(() => new Map<string, { username?: string; password: string }>())
vi.mock("../../repertoire/credential-access", () => ({
  getCredentialStore: vi.fn(() => ({
    get: vi.fn(async (item: string) => {
      const entry = vaultItems.get(item)
      return entry ? { domain: item, username: entry.username, createdAt: "2026-12-21T00:00:00Z" } : null
    }),
    getRawSecret: vi.fn(async (item: string) => vaultItems.get(item)!.password),
  })),
}))

import { SHARED_LOGINS_SERVER_URL, SharedLoginsNotSetUpError, findSharedLogin, listSharedLogins } from "../../repertoire/shared-logins"
import { ACCOUNT_EMAIL, CLIENT_ID, CLIENT_SECRET, MASTER_PASSWORD, ORG_ID, encrypt, fakeBitwarden, syntheticAccount } from "./fixtures/shared-logins-account"

let agentSeq = 0
function configuredAgent(): string {
  const agent = `agent${++agentSeq}`
  vaultItems.set(`ops/bitwarden/${agent}`, { username: ACCOUNT_EMAIL, password: MASTER_PASSWORD })
  vaultItems.set(`ops/bitwarden/${agent}/api-key`, { username: CLIENT_ID, password: CLIENT_SECRET })
  return agent
}

beforeEach(() => vaultItems.clear())

describe("shared logins", () => {
  it("lists the organization logins with names, hosts and usernames only, from Bitwarden's cloud", async () => {
    const account = await syntheticAccount()
    const server = fakeBitwarden(account)
    const result = await listSharedLogins(configuredAgent(), server.deps)
    expect(result).toEqual({
      account: ACCOUNT_EMAIL,
      logins: [
        { name: "GitHub", hosts: ["github.com"], username: "octo-person" },
        { name: "npm", hosts: ["npmjs.com"], username: "npm-person" },
      ],
    })
    expect(JSON.stringify(result)).not.toContain("secret")
    expect(server.calls.every((call) => call.url.startsWith(`${SHARED_LOGINS_SERVER_URL}/`))).toBe(true)
  })

  it("finds a login by host or URL, with its password and notes", async () => {
    const account = await syntheticAccount()
    const server = fakeBitwarden(account)
    const agent = configuredAgent()
    expect((await findSharedLogin(agent, "github.com", server.deps)).login).toEqual({ name: "GitHub", hosts: ["github.com"], username: "octo-person", password: "gh-secret", notes: "recovery in drawer" })
    expect((await findSharedLogin(agent, "https://www.npmjs.com/settings", server.deps)).login).toMatchObject({ name: "npm", password: "npm-secret" })
    expect((await findSharedLogin(agent, "NPM", server.deps)).login).toMatchObject({ name: "npm" })
  })

  it("reuses one login and one sync across reads", async () => {
    const account = await syntheticAccount()
    const server = fakeBitwarden(account)
    const agent = configuredAgent()
    await listSharedLogins(agent, server.deps)
    await findSharedLogin(agent, "npm", server.deps)
    expect(server.calls.filter((call) => call.url.endsWith("/api/sync?excludeDomains=true"))).toHaveLength(1)
  })

  it("never returns the account's personal items, even for the same host", async () => {
    const account = await syntheticAccount()
    const server = fakeBitwarden(account)
    const agent = configuredAgent()
    expect((await findSharedLogin(agent, "ops/bitwarden/agent", server.deps)).login).toBeUndefined()
    const { logins } = await listSharedLogins(agent, server.deps)
    expect(logins.map((login) => login.username)).not.toContain("personal-user")
  })

  it("returns every candidate when a host matches several logins, and none when nothing matches", async () => {
    const account = await syntheticAccount()
    const ciphers = [
      ...account.sync.ciphers,
      { id: "o5", type: 1, organizationId: ORG_ID, name: encrypt("GitHub (work)", account.orgKey), login: { uris: [{ uri: encrypt("https://gist.github.com", account.orgKey) }, { uri: encrypt("not a url", account.orgKey) }, { uri: encrypt("file:///notes", account.orgKey) }] } },
      { id: "n1", type: 2, organizationId: ORG_ID, name: encrypt("a note", account.orgKey), notes: encrypt("x", account.orgKey) },
    ]
    const server = fakeBitwarden(account, { sync: { ...account.sync, ciphers } })
    const agent = configuredAgent()
    const ambiguous = await findSharedLogin(agent, "github.com", server.deps)
    expect(ambiguous.login).toBeUndefined()
    expect(ambiguous.candidates).toEqual([
      { name: "GitHub", hosts: ["github.com"], username: "octo-person" },
      { name: "GitHub (work)", hosts: ["gist.github.com"] },
    ])
    expect((await findSharedLogin(agent, "GitHub (work)", server.deps)).login).toEqual({ name: "GitHub (work)", hosts: ["gist.github.com"] })
    expect(await findSharedLogin(agent, "example.org", server.deps)).toEqual({ account: ACCOUNT_EMAIL, candidates: [] })
    expect(await findSharedLogin(agent, "a b", server.deps)).toEqual({ account: ACCOUNT_EMAIL, candidates: [] })
    expect((await listSharedLogins(agent, server.deps)).logins.map((login) => login.name)).toEqual(["GitHub", "npm", "GitHub (work)"])
  })

  it("says exactly which vault items to add when the account isn't configured", async () => {
    await expect(listSharedLogins("bare")).rejects.toThrow(SharedLoginsNotSetUpError)
    await expect(listSharedLogins("bare")).rejects.toThrow("its vault has no ops/bitwarden/bare or ops/bitwarden/bare/api-key")
    vaultItems.set("ops/bitwarden/half", { username: ACCOUNT_EMAIL, password: MASTER_PASSWORD })
    await expect(findSharedLogin("half", "github.com")).rejects.toThrow(/no ops\/bitwarden\/half\/api-key\. Save ops\/bitwarden\/half with credential_store/)
  })
})
