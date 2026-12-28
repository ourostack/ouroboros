import { execFileSync } from "node:child_process"
import * as crypto from "node:crypto"
import { readFileSync } from "node:fs"

import { beforeEach, describe, expect, it, vi } from "vitest"

const vaultItems = vi.hoisted(() => new Map<string, { username?: string; password: string; notes?: string; website?: string }>())
vi.mock("../../repertoire/credential-access", async (original) => ({
  ...(await original<object>()),
  getCredentialStore: vi.fn(() => ({
    get: vi.fn(async (item: string) => {
      const entry = vaultItems.get(item)
      return entry ? { domain: item, username: entry.username, notes: entry.notes, website: entry.website, createdAt: "2026-12-21T00:00:00Z" } : null
    }),
    getRawSecret: vi.fn(async (item: string) => vaultItems.get(item)!.password),
  })),
}))

import { gateCommandArgs } from "../../heart/daemon/cli-gate"
import { decryptCipherString, type VaultHttpRequest } from "../../repertoire/bitwarden-native"
import { SHARED_LOGINS_SERVER_URL, SharedLoginsNotSetUpError, findSharedLogin, listSharedLogins, shareSecret, sharedPasskeySignIn } from "../../repertoire/shared-logins"
import "../../repertoire/tools-base" // assembles every tool module, so it loads first, as at runtime
import { readSharedLogin } from "../../repertoire/tools-shared-logins"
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
      items: [
        { name: "GitHub", kind: "login", hosts: ["github.com"], username: "octo-person" },
        { name: "npm", kind: "login", hosts: ["npmjs.com"], username: "npm-person" },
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
    expect((await findSharedLogin(agent, "github.com", server.deps)).login).toEqual({ name: "GitHub", kind: "login", hosts: ["github.com"], username: "octo-person", password: "gh-secret", notes: "recovery in drawer" })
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
    const { items } = await listSharedLogins(agent, server.deps)
    expect(items.map((login) => login.username)).not.toContain("personal-user")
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
      { name: "GitHub", kind: "login", hosts: ["github.com"], username: "octo-person" },
      { name: "GitHub (work)", kind: "login", hosts: ["gist.github.com"] },
    ])
    expect((await findSharedLogin(agent, "GitHub (work)", server.deps)).login).toEqual({ name: "GitHub (work)", kind: "login", hosts: ["gist.github.com"] })
    expect(await findSharedLogin(agent, "example.org", server.deps)).toEqual({ account: ACCOUNT_EMAIL, candidates: [] })
    expect(await findSharedLogin(agent, "a b", server.deps)).toEqual({ account: ACCOUNT_EMAIL, candidates: [] })
    expect((await listSharedLogins(agent, server.deps)).items.map((login) => login.name)).toEqual(["GitHub", "npm", "GitHub (work)"])
  })

  // v2's reader is held to the same answers in engine/crates/ouro-vault/tests/vault.rs.
  it("answers for cards and identities as v2's shared_login does, with secrets only in the one asked for", async () => {
    const fixture = (name: string) => JSON.parse(readFileSync(`engine/crates/ouro-vault/tests/fixtures/${name}.json`, "utf8"))
    const written = fixture("written-by-ouro")
    const agent = configuredAgent()
    vaultItems.set(`ops/bitwarden/${agent}`, { username: written.email, password: written.password })
    const { deps } = fakeBitwarden(await syntheticAccount(), { sync: written.sync, tokenKey: written.protectedKey })
    for (const [asked, answer] of Object.entries(fixture("shared-answers"))) {
      const { text, code } = await readSharedLogin(agent, asked, deps)
      const { organizations: _, ...said } = code ? { organizations: [] } : JSON.parse(text)
      expect(code ? text : said, asked).toEqual(answer)
    }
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

    expect(await shareSecret(agent, ITEM, server.deps)).toEqual({ ...place, username: "box-user", outcome: "added" })
    const [created] = writes(server)
    expect(created!.init.method).toBe("POST")
    expect(JSON.parse(created!.init.body!)).toMatchObject({ collectionIds: ["c1"], cipher: { organizationId: ORG_ID } })
    expect(created!.init.body).not.toContain("first-value")
    // A person's app opens it with the organization's key.
    expect((await findSharedLogin(agent, place.name, server.deps)).login).toEqual({ name: place.name, kind: "login", hosts: [], username: "box-user", password: "first-value", notes: "the box in the closet" })

    expect(await shareSecret(agent, ITEM, server.deps)).toEqual({ ...place, username: "box-user", outcome: "unchanged" })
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
    expect((await findSharedLogin(agent, "box.example.test", server.deps)).login).toEqual({ name: "Example", kind: "login", hosts: ["box.example.test"], username: "me", password: "real-value", notes: "the box in the closet\nplan: pro" })
    expect((await shareSecret(agent, ITEM, server.deps)).outcome).toBe("unchanged")

    vaultItems.set(ITEM, { password: record({ url: "https://other.example.test" }, { password: "next-value" }) })
    await shareSecret(agent, ITEM, server.deps)
    expect(await read()).toEqual({ name: "Example", kind: "login", hosts: ["box.example.test"], password: "next-value" })

    // None of these says which secret is the password, so they are copied as they are.
    for (const whole of [record(undefined, { a: "1", b: "2" }), record(undefined, {}), JSON.stringify({ secretFields: { a: "1" } }), "null"]) {
      vaultItems.set(ITEM, { password: whole })
      await shareSecret(agent, ITEM, server.deps)
      expect((await read())!.password).toBe(whole)
    }
    vaultItems.set(ITEM, { password: record(undefined, { token: "only" }) })
    await shareSecret(agent, ITEM, server.deps)
    expect((await read())!.password).toBe("only")
  })

  it("gives a sign-in its website and a plain name, even one shared before without them, and keeps what a person changed", async () => {
    const { account, agent } = await shared()
    const item = "ops/example-shop/ada"
    const source = `${agent}/${item}`
    vaultItems.set(item, { username: "ada", password: "made-up" })
    const server = fakeBitwarden(account)
    expect(await shareSecret(agent, item, server.deps)).toMatchObject({ name: source, outcome: "added" })
    for (const website of ["not a site", "shop", "androidapp://com.example.shop"]) {
      await expect(shareSecret(agent, item, server.deps, { website })).rejects.toThrow(`"${website}" is not a website`)
    }
    const fixed = { name: "Example", website: "shop.example.test", username: "ada" }
    expect(await shareSecret(agent, item, server.deps, { website: "https://shop.example.test/login" })).toMatchObject({ ...fixed, outcome: "updated" })
    expect(await shareSecret(agent, item, server.deps)).toMatchObject({ ...fixed, outcome: "unchanged" })
    // Today's name still finds it.
    expect((await findSharedLogin(agent, source, server.deps)).login).toEqual({ name: "Example", kind: "login", hosts: ["shop.example.test"], username: "ada", password: "made-up" })

    const copy = account.sync.ciphers.at(-1) as { name: string; fields: unknown[]; login: object }
    copy.name = encrypt("Ada's shop", account.orgKey)
    copy.login = { ...copy.login, uris: [{ uri: encrypt("https://other.example.test", account.orgKey) }] }
    copy.fields.push({ type: 0, name: encrypt("PIN hint", account.orgKey), value: encrypt("a person's", account.orgKey) }, { type: 2, name: null, value: null }, { type: 0, name: encrypt("blank", account.orgKey), value: null })
    vaultItems.set(item, { username: "ada", password: "changed" })
    expect(await shareSecret(agent, item, server.deps, { website: "https://shop.example.test", name: "Shop" })).toMatchObject({ name: "Ada's shop", website: "other.example.test", kept: ["website", "name"], outcome: "updated" })
    expect((await findSharedLogin(agent, source, server.deps)).login).toMatchObject({ password: "changed", fields: { "PIN hint": "a person's", blank: "" } })
  })

  it("takes a name for something with no website, and leaves alone an address rule a person wrote", async () => {
    const { account, agent } = await shared()
    const server = fakeBitwarden(account)
    expect(await shareSecret(agent, ITEM, server.deps, { name: "Closet box" })).toMatchObject({ name: "Closet box", outcome: "added" })
    expect(await shareSecret(agent, ITEM, server.deps)).toMatchObject({ name: "Closet box", outcome: "unchanged" })
    const copy = account.sync.ciphers.at(-1) as { login: object }
    copy.login = { ...copy.login, uris: [{ uri: encrypt("^https://.*", account.orgKey) }] }
    expect(await shareSecret(agent, ITEM, server.deps, { website: "box.example.test" })).toMatchObject({ website: "^https://.*", outcome: "unchanged" })
  })

  it("names a login after its site, unless given a name, and never takes an item's own name for its website", async () => {
    const { account, agent } = await shared()
    const server = fakeBitwarden(account)
    for (const [website, name] of [["account.apple.com", "Apple"], ["www.amazon.co.uk", "Amazon"], ["http://192.168.1.1:8443/", "192.168.1.1"], ["org.example", "Org"]]) {
      vaultItems.set(website!, { username: "ada", password: "made-up" })
      expect(await shareSecret(agent, website!, server.deps, { website })).toMatchObject({ name, outcome: "added" })
    }
    // Saved with credential_store's website.
    vaultItems.set("ops/shop", { username: "ada", password: "made-up", website: "https://shop.example.test/" })
    expect(await shareSecret(agent, "ops/shop", server.deps)).toMatchObject({ name: "Example", website: "shop.example.test" })
    expect(await shareSecret(agent, "org.example", server.deps, { name: "Our org" })).toMatchObject({ name: "Our org", outcome: "updated" })
  })

  it("still finds a copy of a key after a person renames it", async () => {
    const { account, agent } = await shared()
    const server = fakeBitwarden(account)
    account.sync.ciphers.push({ id: "old", type: 1, organizationId: ORG_ID, name: encrypt(`${agent}/${ITEM}`, account.orgKey), notes: encrypt("the box in the closet", account.orgKey), login: { username: encrypt("box-user", account.orgKey), password: encrypt("first-value", account.orgKey) } })
    expect((await shareSecret(agent, ITEM, server.deps)).outcome).toBe("updated")
    ;(account.sync.ciphers.at(-1) as { name: string }).name = encrypt("Closet box", account.orgKey)
    expect(await shareSecret(agent, ITEM, server.deps)).toMatchObject({ name: "Closet box", outcome: "unchanged" })
  })

  it("fills in the password of an item with other secrets, which go in hidden fields", async () => {
    const { account, agent } = await shared()
    vaultItems.set("example.com/ada", { password: JSON.stringify({ schemaVersion: 1, publicFields: { username: "ada", url: "https://www.example.com" }, secretFields: { recoveryCodes: "made up", password: "right one" } }) })
    const server = fakeBitwarden(account)
    expect(await shareSecret(agent, "example.com/ada", server.deps)).toMatchObject({ name: "Example", website: "example.com" })
    expect((await findSharedLogin(agent, "example.com", server.deps)).login).toMatchObject({ password: "right one", fields: { recoveryCodes: "made up" } })
    const { cipher } = JSON.parse(writes(server)[0]!.init.body!) as { cipher: { fields: Array<{ type: number }> } }
    expect(cipher.fields.map(({ type }) => type)).toEqual([1, 0])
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
    await expect(shareSecret(agent, ITEM, server.deps)).rejects.toThrow("has 2 copies of")
    expect(writes(server)).toHaveLength(0)
  })

  it("says a secret is too long, how much fits and what to do instead, without any of it", async () => {
    const { account, agent } = await shared()
    const options: { refuseWrites?: Record<string, string[]> } = {}
    const server = fakeBitwarden(account, options)
    const refusal = async (path: string, limit: number) => {
      options.refuseWrites = { [path]: [`The field X exceeds the maximum encrypted value length of ${limit} characters.`] }
      return (await shareSecret(agent, ITEM, server.deps).catch((error: Error) => error) as Error).message
    }
    vaultItems.set(ITEM, { username: "box-user", password: "made-up-".repeat(546) })
    const said = await refusal("Cipher.Login.Password", 5000)
    expect(said).toContain("the password is too long. It is 4368 bytes, and at most 3695 fit (5000 characters once encrypted). Nothing was changed in Bitwarden.")
    // Its own item: `vault item set` would replace everything else this one holds.
    // The lines are run as printed, up to the gate that refuses a command without its --why.
    const commands = said.split("\n").filter((line) => line.startsWith("ouro ")).map((line) =>
      execFileSync("sh", ["-c", `ouro() { printf '%s\\0' "$@"; }\n${line}`], { encoding: "utf8" }).split("\0").slice(0, -1))
    expect(commands.map(gateCommandArgs)).toEqual([
      { kind: "pass", args: ["vault", "item", "set", "--agent", agent, "--item", `parts/${ITEM}`, "--secret-field", "password", "--secret-field", "password-part-2"] },
      { kind: "pass", args: ["vault", "share", "--agent", agent, "--item", `parts/${ITEM}`] },
    ])
    expect(said).toContain("secure note in Bitwarden, which holds up to 7439 bytes")
    expect(said).not.toContain("made-up")

    // Too long for a secure note too.
    vaultItems.set(ITEM, { password: "made-up-".repeat(1000) })
    const longer = await refusal("Cipher.Login.Password", 5000)
    expect(longer).toContain("in 3 parts")
    expect(longer).toContain("--secret-field password --secret-field password-part-2 --secret-field password-part-3\n")
    expect(longer).not.toContain("secure note")

    // The command's prompt takes one line, so a key of several lines isn't sent there.
    vaultItems.set(ITEM, { password: "made-up\n".repeat(546) })
    const lines = await refusal("Cipher.Login.Password", 5000)
    expect(lines).not.toContain("vault item set")
    expect(lines).toContain("secure note in Bitwarden")

    vaultItems.set(ITEM, { password: "p", notes: "made-up-".repeat(1000) })
    const notes = await refusal("Cipher.Notes", 10_000)
    expect(notes).toContain(`Shorten it in ${agent}'s vault, then share it again.`)
    expect(notes).not.toContain("--secret-field")

    expect(await refusal("Cipher.OrganizationId", 0)).toContain("HTTP 400 The model state is invalid. Cipher.OrganizationId: ")
  })

  it("says so when the server took the write but doesn't have it", async () => {
    const { account, agent } = await shared()
    await expect(shareSecret(agent, ITEM, fakeBitwarden(account, { dropWrites: true }).deps)).rejects.toThrow("reading it back did not give the same values")
  })
})

describe("shared passkey sign-in", () => {
  // A GitHub passkey the owner shares, its fido2 fields encrypted with the organization key like the GitHub login item.
  type GhPasskeyOptions = { counter?: string; id?: string; username?: string | null; userHandle?: string | null; duplicate?: boolean }
  function addGhPasskey(account: Awaited<ReturnType<typeof syntheticAccount>>, { counter = "41", id = "gh-pk", username = "octo-owner", userHandle = "user-handle", duplicate = false }: GhPasskeyOptions = {}) {
    const credentialId = crypto.randomBytes(16)
    const privateKeyPkcs8 = crypto.generateKeyPairSync("ec", { namedCurve: "P-256" }).privateKey.export({ type: "pkcs8", format: "der" }) as Buffer
    const makeCred = () => ({
      credentialId: encrypt(`b64.${crypto.randomBytes(16).toString("base64url")}`, account.orgKey),
      keyValue: encrypt((crypto.generateKeyPairSync("ec", { namedCurve: "P-256" }).privateKey.export({ type: "pkcs8", format: "der" }) as Buffer).toString("base64url"), account.orgKey),
      rpId: encrypt("github.com", account.orgKey),
      userName: encrypt("octo-owner", account.orgKey),
      counter: encrypt(counter, account.orgKey),
    })
    const fido2Credentials: unknown[] = [{
      credentialId: encrypt(`b64.${credentialId.toString("base64url")}`, account.orgKey),
      keyValue: encrypt(privateKeyPkcs8.toString("base64url"), account.orgKey),
      rpId: encrypt("github.com", account.orgKey),
      ...(userHandle ? { userHandle: encrypt(Buffer.from(userHandle).toString("base64url"), account.orgKey) } : {}),
      userName: encrypt("octo-owner", account.orgKey),
      counter: encrypt(counter, account.orgKey),
    }]
    if (duplicate) fido2Credentials.push(makeCred()) // two passkeys for github.com in the one item
    account.sync.ciphers.push({
      id, type: 1, organizationId: ORG_ID, revisionDate: "2026-12-22T00:00:00Z",
      name: encrypt("GitHub passkey", account.orgKey),
      login: {
        ...(username ? { username: encrypt(username, account.orgKey) } : {}),
        uris: [{ uri: encrypt("https://github.com/login", account.orgKey) }],
        fido2Credentials,
      },
    })
    return { credentialId, privateKeyPkcs8 }
  }

  const counterOf = (account: Awaited<ReturnType<typeof syntheticAccount>>, id = "gh-pk") => {
    const cipher = (account.sync.ciphers as Array<{ id: string; login?: { fido2Credentials?: Array<{ counter: string }> } }>).find((entry) => entry.id === id)!
    return Number(decryptCipherString(cipher.login!.fido2Credentials![0]!.counter, account.orgKey).toString("utf8"))
  }

  it("resolves the one shared passkey for the site, private key and username and all", async () => {
    const account = await syntheticAccount()
    const { credentialId, privateKeyPkcs8 } = addGhPasskey(account)
    const signin = await sharedPasskeySignIn(configuredAgent(), "github.com", fakeBitwarden(account).deps)
    expect(signin.username).toBe("octo-owner")
    expect(signin.counter).toBe(41)
    expect(signin.credential.rpId).toBe("github.com")
    expect(signin.credential.isResidentCredential).toBe(true)
    expect(Buffer.from(signin.credential.credentialId, "base64").equals(credentialId)).toBe(true)
    expect(Buffer.from(signin.credential.privateKey, "base64").equals(privateKeyPkcs8)).toBe(true)
    expect(JSON.stringify({ u: signin.username, c: signin.counter })).not.toContain(privateKeyPkcs8.toString("base64"))
  })

  it("sends exactly the number it saves, a fresh one for each press", async () => {
    const account = await syntheticAccount()
    addGhPasskey(account)
    const signin = await sharedPasskeySignIn(configuredAgent(), "github.com", fakeBitwarden(account).deps)
    expect(await signin.next()).toBe(42)
    expect(counterOf(account)).toBe(42)
    expect(await signin.next()).toBe(43)
    expect(counterOf(account)).toBe(43)
  })

  it("retries a save the server refuses as out of date, taking the next number", async () => {
    const account = await syntheticAccount()
    addGhPasskey(account)
    const server = fakeBitwarden(account)
    const inner = server.deps.request
    let puts = 0
    const deps = { ...server.deps, request: async (url: string, init: VaultHttpRequest) => {
      if (init.method === "PUT" && new URL(url).pathname.startsWith("/api/ciphers/") && ++puts === 1) return { status: 400, body: JSON.stringify({ message: "The client copy of this cipher is out of date." }) }
      return inner(url, init)
    } }
    const signin = await sharedPasskeySignIn(configuredAgent(), "github.com", deps)
    expect(await signin.next()).toBe(42)
    expect(counterOf(account)).toBe(42)
    expect(puts).toBe(2)
  })

  it("gives up, without signing, when the save keeps conflicting", async () => {
    const account = await syntheticAccount()
    addGhPasskey(account)
    const server = fakeBitwarden(account)
    const inner = server.deps.request
    let puts = 0
    const deps = { ...server.deps, request: async (url: string, init: VaultHttpRequest) => {
      if (init.method === "PUT" && new URL(url).pathname.startsWith("/api/ciphers/")) { puts++; return { status: 409, body: JSON.stringify({ message: "The client copy of this cipher is out of date." }) } }
      return inner(url, init)
    } }
    const signin = await sharedPasskeySignIn(configuredAgent(), "github.com", deps)
    await expect(signin.next()).rejects.toThrow("after repeated conflicts")
    expect(puts).toBe(3)
    expect(counterOf(account)).toBe(41)
  })

  it("surfaces a save error that isn't a conflict, without retrying or signing", async () => {
    const account = await syntheticAccount()
    addGhPasskey(account)
    const server = fakeBitwarden(account)
    const inner = server.deps.request
    let puts = 0
    const deps = { ...server.deps, request: async (url: string, init: VaultHttpRequest) => {
      if (init.method === "PUT" && new URL(url).pathname.startsWith("/api/ciphers/")) { puts++; return { status: 500, body: JSON.stringify({ message: "boom" }) } }
      return inner(url, init)
    } }
    const signin = await sharedPasskeySignIn(configuredAgent(), "github.com", deps)
    await expect(signin.next()).rejects.toThrow("HTTP 500")
    expect(puts).toBe(1)
    expect(counterOf(account)).toBe(41)
  })

  it("refuses a counter-0 passkey, so the owner's own copy keeps working", async () => {
    const account = await syntheticAccount()
    addGhPasskey(account, { counter: "0" })
    await expect(sharedPasskeySignIn(configuredAgent(), "github.com", fakeBitwarden(account).deps)).rejects.toThrow("counter 0")
  })

  it("stops unless exactly one shared passkey matches the site", async () => {
    const none = await syntheticAccount()
    await expect(sharedPasskeySignIn(configuredAgent(), "github.com", fakeBitwarden(none).deps)).rejects.toThrow("shares 0 passkeys for github.com")
    const two = await syntheticAccount()
    addGhPasskey(two)
    addGhPasskey(two, { counter: "5", id: "gh-pk-2" })
    await expect(sharedPasskeySignIn(configuredAgent(), "github.com", fakeBitwarden(two).deps)).rejects.toThrow("shares 2 passkeys for github.com")
  })

  it("surfaces an error other than 'no passkey' while scanning the shared items", async () => {
    const account = await syntheticAccount()
    addGhPasskey(account, { duplicate: true }) // one item carrying two github.com passkeys is neither "none" nor "one"
    await expect(sharedPasskeySignIn(configuredAgent(), "github.com", fakeBitwarden(account).deps)).rejects.toThrow(/has 2 passkeys for github\.com/)
  })

  it("refuses at press time when the counter has dropped to something unusable since it resolved", async () => {
    const account = await syntheticAccount()
    addGhPasskey(account)
    const server = fakeBitwarden(account)
    const signin = await sharedPasskeySignIn(configuredAgent(), "github.com", server.deps)
    const cipher = (account.sync.ciphers as Array<{ id: string; login?: { fido2Credentials?: Array<{ counter: string }> } }>).find((entry) => entry.id === "gh-pk")!
    cipher.login!.fido2Credentials![0]!.counter = encrypt("0", account.orgKey) // owner's vault reset under us
    await expect(signin.next()).rejects.toThrow("refusing to sign")
  })

  it("does not sign when the server takes the write but the counter reads back unchanged", async () => {
    const account = await syntheticAccount()
    addGhPasskey(account)
    const signin = await sharedPasskeySignIn(configuredAgent(), "github.com", fakeBitwarden(account, { dropWrites: true }).deps)
    await expect(signin.next()).rejects.toThrow("did not take")
    expect(counterOf(account)).toBe(41)
  })

  it("resolves a passkey that carries no username or user handle", async () => {
    const account = await syntheticAccount()
    const { credentialId } = addGhPasskey(account, { username: null, userHandle: null })
    const signin = await sharedPasskeySignIn(configuredAgent(), "github.com", fakeBitwarden(account).deps)
    expect(signin.username).toBeUndefined()
    expect(signin.credential.userHandle).toBeUndefined()
    expect(Buffer.from(signin.credential.credentialId, "base64").equals(credentialId)).toBe(true)
  })

  it("catches up to the count the authenticator already reached, not just the stored one", async () => {
    const account = await syntheticAccount()
    addGhPasskey(account) // stored 41
    const signin = await sharedPasskeySignIn(configuredAgent(), "github.com", fakeBitwarden(account).deps)
    // The key has already signed up to 44 this session (two assertions after one arm, say); the next number must clear it.
    expect(await signin.next(44)).toBe(45)
    expect(counterOf(account)).toBe(45)
  })

  it("settle() raises the stored count to what the authenticator reached, so the vault never lags GitHub", async () => {
    const account = await syntheticAccount()
    addGhPasskey(account) // stored 41
    const signin = await sharedPasskeySignIn(configuredAgent(), "github.com", fakeBitwarden(account).deps)
    await signin.settle(50)
    expect(counterOf(account)).toBe(50)
  })

  it("settle() retries a conflicted save and still lands the authenticator's count", async () => {
    const account = await syntheticAccount()
    addGhPasskey(account) // stored 41
    const server = fakeBitwarden(account)
    const inner = server.deps.request
    let puts = 0
    const deps = { ...server.deps, request: async (url: string, init: VaultHttpRequest) => {
      if (init.method === "PUT" && new URL(url).pathname.startsWith("/api/ciphers/") && ++puts === 1) return { status: 409, body: JSON.stringify({ message: "The client copy of this cipher is out of date." }) }
      return inner(url, init)
    } }
    const signin = await sharedPasskeySignIn(configuredAgent(), "github.com", deps)
    await signin.settle(60) // the key reached 60; the vault must catch up even through a conflict
    expect(counterOf(account)).toBe(60)
    expect(puts).toBe(2)
  })

  it("accepts a read-back whose keys come back in a different case", async () => {
    const pascalize = (value: unknown): unknown => {
      if (Array.isArray(value)) return value.map(pascalize)
      if (value && typeof value === "object") return Object.fromEntries(Object.entries(value as Record<string, unknown>).map(([k, v]) => [k.charAt(0).toUpperCase() + k.slice(1), pascalize(v)]))
      return value
    }
    const account = await syntheticAccount()
    addGhPasskey(account)
    const server = fakeBitwarden(account)
    const inner = server.deps.request
    const deps = { ...server.deps, request: async (url: string, init: VaultHttpRequest) => {
      const answer = await inner(url, init)
      if (init.method === "PUT" && new URL(url).pathname.startsWith("/api/ciphers/")) {
        account.sync.ciphers = (account.sync.ciphers as unknown[]).map((c) => pascalize(c)) as never // server echoes PascalCase
      }
      return answer
    } }
    const signin = await sharedPasskeySignIn(configuredAgent(), "github.com", deps)
    expect(await signin.next()).toBe(42) // the case change alone is not "more than its counter"
  })

  it("settle() writes nothing when the vault already holds the authenticator's count, or the count is unreadable", async () => {
    const account = await syntheticAccount()
    addGhPasskey(account) // stored 41
    const server = fakeBitwarden(account)
    const signin = await sharedPasskeySignIn(configuredAgent(), "github.com", server.deps)
    const before = server.calls.length
    await signin.settle(41)
    await signin.settle(10)
    await signin.settle(Number.NaN) // an unreadable authenticator count: do nothing rather than guess
    expect(counterOf(account)).toBe(41)
    expect(server.calls.filter((c, i) => i >= before && c.init.method === "PUT")).toHaveLength(0)
  })

  it("ignores an unreadable observed count and still raises from the stored one", async () => {
    const account = await syntheticAccount()
    addGhPasskey(account) // stored 41
    const signin = await sharedPasskeySignIn(configuredAgent(), "github.com", fakeBitwarden(account).deps)
    expect(await signin.next(Number.NaN)).toBe(42) // max(41, 0) + 1
    expect(counterOf(account)).toBe(42)
  })

  it("does not sign when the read-back shows anything but the counter changed", async () => {
    const account = await syntheticAccount()
    addGhPasskey(account)
    const server = fakeBitwarden(account)
    const inner = server.deps.request
    const deps = { ...server.deps, request: async (url: string, init: VaultHttpRequest) => {
      const answer = await inner(url, init)
      if (init.method === "PUT" && new URL(url).pathname.startsWith("/api/ciphers/")) {
        const stored = (account.sync.ciphers as Array<{ id: string; name?: unknown; login?: unknown }>).find((entry) => entry.id === "gh-pk")!
        delete stored.name // the server "loses" a field on the way back
        delete stored.login // ...and the whole login block, so the read-back has no passkey array to blank
      }
      return answer
    } }
    const signin = await sharedPasskeySignIn(configuredAgent(), "github.com", deps)
    await expect(signin.next()).rejects.toThrow("more than its counter")
  })

  it("does not sign when the item has vanished from the read-back", async () => {
    const account = await syntheticAccount()
    addGhPasskey(account)
    const server = fakeBitwarden(account)
    const inner = server.deps.request
    const deps = { ...server.deps, request: async (url: string, init: VaultHttpRequest) => {
      const answer = await inner(url, init)
      if (init.method === "PUT" && new URL(url).pathname.startsWith("/api/ciphers/")) {
        account.sync.ciphers = (account.sync.ciphers as Array<{ id: string }>).filter((entry) => entry.id !== "gh-pk") // the item is gone on read-back
      }
      return answer
    } }
    const signin = await sharedPasskeySignIn(configuredAgent(), "github.com", deps)
    await expect(signin.next()).rejects.toThrow("more than its counter")
  })

  // Bitwarden also returns the item's stored record as JSON text in a top-level `data`. A counter save leaves it out,
  // and the server rebuilds it from what was sent. `rebuilt` can change that record or replace its text.
  type StoredRecord = Record<string, unknown> & { Fido2Credentials: Array<Record<string, unknown>> }
  async function signInWithStoredRecord({ first, rebuilt = (record) => JSON.stringify(record) }: { first?: string | null; rebuilt?: (record: StoredRecord) => string | null } = {}) {
    const account = await syntheticAccount()
    addGhPasskey(account)
    const stored = () => (account.sync.ciphers as Array<{ id: string; data?: string | null; login: { fido2Credentials: Array<Record<string, unknown>> } }>).find((entry) => entry.id === "gh-pk")!
    const record = (): StoredRecord => ({
      Fido2Credentials: stored().login.fido2Credentials.map((cred) => ({ KeyValue: cred.keyValue, Counter: cred.counter })),
      ServerOnly: "kept",
    })
    stored().data = first === undefined ? JSON.stringify(record()) : first
    const server = fakeBitwarden(account)
    const deps = { ...server.deps, request: async (url: string, init: VaultHttpRequest) => {
      const answer = await server.deps.request(url, init)
      if (init.method === "PUT" && new URL(url).pathname.startsWith("/api/ciphers/")) stored().data = rebuilt(record())
      return answer
    } }
    return { account, signin: await sharedPasskeySignIn(configuredAgent(), "github.com", deps) }
  }

  it("signs when only the counter inside the server's stored record changed", async () => {
    const { account, signin } = await signInWithStoredRecord()
    expect(await signin.next()).toBe(42)
    expect(await signin.next()).toBe(43)
    expect(counterOf(account)).toBe(43)
  })

  it.each<[string, (record: StoredRecord) => string]>([
    ["the private key changed", (record) => { record.Fido2Credentials[0]!.KeyValue = "2.changed"; return JSON.stringify(record) }],
    ["a field only the server knows changed", (record) => JSON.stringify({ ...record, ServerOnly: "changed" })],
    ["a field only the server knows disappeared", (record) => { delete record.ServerOnly; return JSON.stringify(record) }],
  ])("does not sign when, only inside the server's stored record, %s", async (_what, rebuilt) => {
    const { signin } = await signInWithStoredRecord({ rebuilt })
    await expect(signin.next()).rejects.toThrow("more than its counter")
  })

  it.each<[string, string | null, string]>([
    ["empty", null, "opaque"],
    ["not JSON", "opaque-1", "opaque-2"],
    ["JSON but not an object", "[1]", "[2]"],
  ])("does not sign when a stored record that is %s changed, and signs when it didn't", async (_what, first, second) => {
    const changed = await signInWithStoredRecord({ first, rebuilt: () => second })
    await expect(changed.signin.next()).rejects.toThrow("more than its counter")
    const same = await signInWithStoredRecord({ first, rebuilt: () => first })
    expect(await same.signin.next()).toBe(42)
  })
})
