import * as crypto from "node:crypto"
import { describe, expect, it, vi } from "vitest"

vi.mock("../../nerves/runtime", () => ({ emitNervesEvent: vi.fn() }))

import { NativeVaultReader, NativeVaultUnsupportedError, decryptOrganizationKeys, decryptSyncItems } from "../../repertoire/bitwarden-native"
import { ACCOUNT_EMAIL, CLIENT_ID, CLIENT_SECRET, MASTER_PASSWORD, ORG_ID, encrypt, fakeBitwarden, syntheticAccount, wrapForAccount } from "./fixtures/shared-logins-account"

const SERVER = "https://vault.example.test"

describe("organization items", () => {
  it("unwraps the organization keys with the account's private key", async () => {
    const account = await syntheticAccount()
    const keys = decryptOrganizationKeys(account.sync, account.userKey)
    expect([...keys.keys()]).toEqual([ORG_ID])
    expect(keys.get(ORG_ID)!.equals(account.orgKey)).toBe(true)
  })

  it("accepts RSA-OAEP-SHA256 organization keys, and needs no private key without organizations", async () => {
    const account = await syntheticAccount()
    const sync = { profile: { ...(account.sync.profile as object), organizations: [{ id: "o", key: wrapForAccount(account.orgKey, "sha256") }] }, ciphers: [] }
    expect(decryptOrganizationKeys(sync, account.userKey).get("o")!.equals(account.orgKey)).toBe(true)
    expect(decryptOrganizationKeys({ profile: { organizations: [] } }, account.userKey).size).toBe(0)
    expect(decryptOrganizationKeys({}, account.userKey).size).toBe(0)
  })

  it("refuses organization keys it does not implement, and organizations with no private key", async () => {
    const account = await syntheticAccount()
    const profile = account.sync.profile as { privateKey: string }
    expect(() => decryptOrganizationKeys({ profile: { ...profile, organizations: [{ id: "o", key: "6.abc|def" }] } }, account.userKey)).toThrow(NativeVaultUnsupportedError)
    expect(() => decryptOrganizationKeys({ profile: { ...profile, organizations: [{ id: "o", key: "abc" }] } }, account.userKey)).toThrow("type unknown")
    expect(() => decryptOrganizationKeys({ profile: { organizations: [{ id: "o", key: "4.abc" }] } }, account.userKey)).toThrow("no private key")
    const short = wrapForAccount(Buffer.alloc(32))
    expect(() => decryptOrganizationKeys({ profile: { ...profile, organizations: [{ id: "o", key: short }] } }, account.userKey)).toThrow("32-byte organization key")
  })

  it("decrypts only organization items when asked, with the item key or the organization key", async () => {
    const account = await syntheticAccount()
    const { items, skipped } = decryptSyncItems(account.sync, account.userKey, { organizations: true })
    expect(items.map((item) => [item.id, item.name, item.login?.username, item.login?.password, item.organizationId])).toEqual([
      ["o1", "GitHub", "octo-person", "gh-secret", ORG_ID],
      ["o2", "npm", "npm-person", "npm-secret", ORG_ID],
    ])
    expect(skipped).toBe(3)
  })

  it("keeps personal reads unchanged: organization items stay out and items carry no organization", async () => {
    const account = await syntheticAccount()
    const { items } = decryptSyncItems(account.sync, account.userKey)
    expect(items.map((item) => item.id)).toEqual(["p1"])
    expect(items[0]).not.toHaveProperty("organizationId")
  })
})

describe("API-key login", () => {
  function apiKeyReader(server: ReturnType<typeof fakeBitwarden>, overrides: { secret?: string; password?: string } = {}) {
    return new NativeVaultReader(SERVER, ACCOUNT_EMAIL, overrides.password ?? MASTER_PASSWORD, server.deps, {
      apiKey: { clientId: CLIENT_ID, clientSecret: overrides.secret ?? CLIENT_SECRET },
      organizations: true,
    })
  }

  it("logs in with client_credentials, as this device, and reads the organization items", async () => {
    const account = await syntheticAccount()
    const server = fakeBitwarden(account)
    const items = await apiKeyReader(server).items()
    expect(items.map((item) => item.name)).toEqual(["GitHub", "npm"])
    const token = server.calls.find((call) => call.url.endsWith("/identity/connect/token"))!
    const form = new URLSearchParams(token.init.body)
    expect(Object.fromEntries(form)).toMatchObject({ grant_type: "client_credentials", scope: "api", client_id: CLIENT_ID, client_secret: CLIENT_SECRET, deviceType: "24", deviceName: "ouro" })
    expect(form.get("deviceIdentifier")).toMatch(/^[0-9a-f-]{36}$/)
    expect(form.has("password")).toBe(false)
    expect(token.init.headers).not.toHaveProperty("auth-email")
    expect(token.init.headers).toMatchObject({ "bitwarden-client-name": "cli", "bitwarden-client-version": expect.stringMatching(/^\d{4}\.\d+\.\d+$/), "device-type": "24" })
  })

  it("names a rejected API key", async () => {
    const account = await syntheticAccount()
    await expect(apiKeyReader(fakeBitwarden(account), { secret: "wrong" }).items()).rejects.toThrow("the saved API key (client_id and client_secret) was rejected")
  })

  it("names a master password that does not decrypt the account's key", async () => {
    const account = await syntheticAccount()
    await expect(apiKeyReader(fakeBitwarden(account), { password: "wrong password" }).items()).rejects.toThrow("the saved master password does not decrypt the account's key")
  })

  it("still refuses a user key it does not implement", async () => {
    const account = await syntheticAccount()
    const server = fakeBitwarden(account, { tokenKey: encrypt(crypto.randomBytes(32), account.stretched) })
    await expect(apiKeyReader(server).items()).rejects.toThrow(NativeVaultUnsupportedError)
  })
})
