import { beforeEach, describe, expect, it, vi } from "vitest"

const vaultItems = vi.hoisted(() => new Map<string, { username?: string; password: string; notes?: string }>())
vi.mock("../../repertoire/credential-access", () => ({
  getCredentialStore: vi.fn(() => ({
    get: vi.fn(async (item: string) => {
      const entry = vaultItems.get(item)
      return entry ? { domain: item, username: entry.username, notes: entry.notes, createdAt: "2026-12-21T00:00:00Z" } : null
    }),
    getRawSecret: vi.fn(async (item: string) => vaultItems.get(item)!.password),
  })),
}))

import { SHARED_LOGINS_SERVER_URL, SharedLoginsNotSetUpError, findSharedLogin, listSharedLogins, shareSecret } from "../../repertoire/shared-logins"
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
      organizations: [
        { name: "", people: "couldn't be read: HTTP 403" },
        { name: "", people: "couldn't be read: HTTP 404" },
      ],
      logins: [
        { name: "GitHub", hosts: ["github.com"], username: "octo-person" },
        { name: "npm", hosts: ["npmjs.com"], username: "npm-person" },
      ],
    })
    expect(JSON.stringify(result)).not.toContain("secret")
    expect(server.calls.every((call) => call.url.startsWith(`${SHARED_LOGINS_SERVER_URL}/`))).toBe(true)
  })

  it("says who belongs to the agent's organization, even before anything is shared", async () => {
    const account = await syntheticAccount()
    account.sync.profile = { ...(account.sync.profile as object), organizations: [{ id: ORG_ID, name: "Home" }] }
    account.sync.ciphers = []
    const members = {
      data: [
        { email: "person@example.test", name: "A Person", status: 2 },
        { email: "new@example.test", name: null, status: 0 },
        { status: 9 },
      ],
    }
    const { organizations } = await listSharedLogins(configuredAgent(), fakeBitwarden(account, { members }).deps)
    expect(organizations).toEqual([{
      name: "Home",
      people: [
        { email: "person@example.test", name: "A Person", membership: "confirmed" },
        { email: "new@example.test", membership: "invited" },
        { email: "", membership: "unknown" },
      ],
    }])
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
    await expect(findSharedLogin("half", "github.com")).rejects.toThrow(/no ops\/bitwarden\/half\/api-key\. Save ops\/bitwarden\/half \(username/)
  })
})

describe("sharing a secret", () => {
  const ITEM = "ops/macos-login/box"

  async function shared(collections?: (orgKey: Buffer) => unknown[]) {
    const account = await syntheticAccount()
    const named = (id: string, name: string, extra: object = {}) => ({ id, organizationId: ORG_ID, name: encrypt(name, account.orgKey), ...extra })
    account.sync.collections = collections?.(account.orgKey) ?? [named("c1", "agents"), named("c2", "family", { readOnly: true })]
    const agent = configuredAgent()
    vaultItems.set(ITEM, { username: "box-user", password: "first-value", notes: "the box in the closet" })
    return { account, agent, named }
  }
  const writes = (server: ReturnType<typeof fakeBitwarden>) => server.calls.filter((call) => call.url.includes("/api/ciphers"))

  it("adds the item to the shared collection, leaves it alone while it matches, and updates it in place", async () => {
    const { account, agent } = await shared()
    const server = fakeBitwarden(account)
    const place = { name: `${agent}/${ITEM}`, organization: "", collection: "agents" }

    expect(await shareSecret(agent, ITEM, server.deps)).toEqual({ ...place, outcome: "added" })
    const [created] = writes(server)
    expect(created!.init.method).toBe("POST")
    expect(JSON.parse(created!.init.body!)).toMatchObject({ collectionIds: ["c1"], cipher: { organizationId: ORG_ID } })
    expect(created!.init.body).not.toContain("first-value")
    // A person's app opens it with the organization's key.
    expect((await findSharedLogin(agent, place.name, server.deps)).login).toEqual({ name: place.name, hosts: [], username: "box-user", password: "first-value", notes: "the box in the closet" })

    expect(await shareSecret(agent, ITEM, server.deps)).toEqual({ ...place, outcome: "unchanged" })
    expect(writes(server)).toHaveLength(1)

    vaultItems.set(ITEM, { password: "second-value" })
    expect(await shareSecret(agent, ITEM, server.deps)).toEqual({ ...place, outcome: "updated" })
    expect(writes(server)[1]!.init.method).toBe("PUT")
    expect(JSON.parse(writes(server)[1]!.init.body!)).toMatchObject({ organizationId: ORG_ID })
    expect((await findSharedLogin(agent, place.name, server.deps)).login).toMatchObject({ password: "second-value" })
    expect(account.sync.ciphers).toHaveLength(6)
  })

  it("keeps an updated item's own key and the addresses a person gave it", async () => {
    const { account, agent } = await shared()
    const itemKey = Buffer.alloc(64, 9)
    account.sync.ciphers.push({ id: "mine", type: 1, organizationId: ORG_ID, key: encrypt(itemKey, account.orgKey), name: encrypt(`${agent}/${ITEM}`, itemKey), login: { username: encrypt("box-user", itemKey), password: encrypt("old", itemKey), uris: [{ uri: encrypt("https://box.example.test", itemKey) }] } })
    const server = fakeBitwarden(account)
    expect((await shareSecret(agent, ITEM, server.deps)).outcome).toBe("updated")
    expect((await findSharedLogin(agent, "box.example.test", server.deps)).login).toMatchObject({ password: "first-value" })
  })

  it("shares an item stored with fields as an ordinary login, and corrects a copy of its raw record", async () => {
    const { account, agent } = await shared()
    const record = (publicFields: object | undefined, secretFields: object) => JSON.stringify({ schemaVersion: 1, updatedAt: "2026-01-01T00:00:00.000Z", publicFields, secretFields })
    const site = record({ url: "https://box.example.test/login", username: "me", plan: "pro" }, { password: "real-value" })
    vaultItems.set(ITEM, { password: site, notes: "the box in the closet" })
    account.sync.ciphers.push({ id: "raw", type: 1, organizationId: ORG_ID, name: encrypt(`${agent}/${ITEM}`, account.orgKey), login: { password: encrypt(site, account.orgKey) } })
    const server = fakeBitwarden(account)
    const read = async () => (await findSharedLogin(agent, `${agent}/${ITEM}`, server.deps)).login
    expect((await shareSecret(agent, ITEM, server.deps)).outcome).toBe("updated")
    expect((await findSharedLogin(agent, "box.example.test", server.deps)).login).toEqual({ name: `${agent}/${ITEM}`, hosts: ["box.example.test"], username: "me", password: "real-value", notes: "the box in the closet\nplan: pro" })
    expect((await shareSecret(agent, ITEM, server.deps)).outcome).toBe("unchanged")

    vaultItems.set(ITEM, { password: record({ url: "https://other.example.test" }, { password: "next-value" }) })
    await shareSecret(agent, ITEM, server.deps)
    expect(await read()).toEqual({ name: `${agent}/${ITEM}`, hosts: ["box.example.test"], password: "next-value" })

    // None of these has one secret that is the password, so they are copied as they are.
    for (const whole of [record(undefined, { a: "1", b: "2" }), record(undefined, {}), JSON.stringify({ secretFields: { a: "1" } }), "null"]) {
      vaultItems.set(ITEM, { password: whole })
      await shareSecret(agent, ITEM, server.deps)
      expect((await read())!.password).toBe(whole)
    }
    vaultItems.set(ITEM, { password: record(undefined, { token: "only" }) })
    await shareSecret(agent, ITEM, server.deps)
    expect((await read())!.password).toBe("only")
  })

  it("names the organization, and picks the collection called agents among several", async () => {
    const { account, agent, named } = await shared()
    account.sync.profile = { ...(account.sync.profile as object), organizations: (account.sync.profile as { organizations: object[] }).organizations.map((org) => ({ ...org, name: "Home" })) }
    account.sync.collections = [named("c1", "Agents"), named("c2", "family"), named("c3", "x", { organizationId: "org-pending" }), { organizationId: ORG_ID }, {}]
    expect(await shareSecret(agent, ITEM, fakeBitwarden(account).deps)).toMatchObject({ organization: "Home", collection: "Agents" })
  })

  it("refuses, writing nothing, when it can't tell where to put the item", async () => {
    const { account, agent, named } = await shared()
    const server = fakeBitwarden(account)
    await expect(shareSecret(agent, "missing", server.deps)).rejects.toThrow(`${agent}'s vault has no item "missing". Nothing was shared.`)
    account.sync.collections = [named("c1", "one"), { id: "c2", organizationId: ORG_ID, name: null }]
    await expect(shareSecret(agent, ITEM, server.deps)).rejects.toThrow('"one" in "", "" in "". Rename the one to use to "agents".')
    account.sync.collections = undefined
    await expect(shareSecret(agent, ITEM, server.deps)).rejects.toThrow("can't write to any shared collection")
    account.sync.collections = [named("c1", "agents")]
    for (const id of ["d1", "d2"]) account.sync.ciphers.push({ id, type: 1, organizationId: ORG_ID, name: encrypt(`${agent}/${ITEM}`, account.orgKey), login: {} })
    await expect(shareSecret(agent, ITEM, server.deps)).rejects.toThrow("has 2 items called")
    expect(writes(server)).toHaveLength(0)
  })

  it("says so when the server took the write but doesn't have it", async () => {
    const { account, agent } = await shared()
    await expect(shareSecret(agent, ITEM, fakeBitwarden(account, { dropWrites: true }).deps)).rejects.toThrow("reading it back did not give the same values")
  })
})
