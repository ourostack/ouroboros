import { beforeEach, describe, expect, it, vi } from "vitest"

const listSharedLogins = vi.hoisted(() => vi.fn())
const findSharedLogin = vi.hoisted(() => vi.fn())
vi.mock("../../repertoire/shared-logins", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../repertoire/shared-logins")>()),
  listSharedLogins,
  findSharedLogin,
}))
vi.mock("../../heart/identity", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../heart/identity")>()),
  getAgentName: () => "slugger",
}))

// tools-base assembles every tool module and tools-shared-logins imports withCode from it, so load tools-base first, as the runtime does.
import "../../repertoire/tools-base"
import { SharedLoginsNotSetUpError } from "../../repertoire/shared-logins"
import { sharedLoginToolDefinitions } from "../../repertoire/tools-shared-logins"
import { guardInvocation } from "../../repertoire/guardrails"

const tool = sharedLoginToolDefinitions[0]!
const ACCOUNT = "agent-bw@example.test"
const ORGANIZATIONS = [{ name: "Home", people: [{ email: "person@example.test", membership: "confirmed" }] }]
const LOGINS = [
  { name: "GitHub", kind: "login", hosts: ["github.com"], username: "octo-person" },
  { name: "notes only", kind: "login", hosts: [] },
]

beforeEach(() => {
  listSharedLogins.mockReset()
  findSharedLogin.mockReset()
})

describe("shared_login", () => {
  it("has one read-only card in turn-vault that explains every error it returns", () => {
    expect(sharedLoginToolDefinitions.map((d) => d.tool.function.name)).toEqual(["shared_login"])
    expect(tool.ax).toMatchObject({ id: "tool:shared_login", group: "turn-vault", effect: "read", idempotent: true })
    expect(tool.ax!.errors!.map((e) => e.code)).toEqual(["guardrail-blocked", "shared-logins-not-set-up", "shared-login-not-found", "shared-login-ambiguous", "shared-logins-read-failed"])
    expect(tool.riskProfile).toMatchObject({ mutates: "none", risk: "low" })
  })

  it("lists shared logins without passwords, and says how to get one", async () => {
    listSharedLogins.mockResolvedValue({ account: ACCOUNT, organizations: ORGANIZATIONS, items: LOGINS })
    const result = await tool.handler({})
    expect(JSON.parse(result)).toEqual({ account: ACCOUNT, organizations: ORGANIZATIONS, items: LOGINS, next: "Ask again with an item's name, or a login's host, to get its password or fields." })
    expect(listSharedLogins).toHaveBeenCalledWith("slugger", undefined)
  })

  it("explains how sharing works when nothing is shared", async () => {
    listSharedLogins.mockResolvedValue({ account: ACCOUNT, organizations: ORGANIZATIONS, items: [] })
    expect(JSON.parse(await tool.handler({ login: " " }))).toEqual({ account: ACCOUNT, organizations: ORGANIZATIONS, items: [], next: `Nothing is shared with ${ACCOUNT} yet. A person shares a login, card or identity by moving it from their Bitwarden into a collection of an organization ${ACCOUNT} belongs to.` })
  })

  it("returns the one login a name or host finds", async () => {
    findSharedLogin.mockResolvedValue({ account: ACCOUNT, login: { ...LOGINS[0], password: "gh-secret" }, candidates: [] })
    expect(JSON.parse(await tool.handler({ login: "github.com" }))).toEqual({ ...LOGINS[0], password: "gh-secret" })
    expect(findSharedLogin).toHaveBeenCalledWith("slugger", "github.com", undefined)
  })

  it("names the candidates when several match", async () => {
    findSharedLogin.mockResolvedValue({ account: ACCOUNT, candidates: LOGINS })
    expect(await tool.handler({ login: "github.com" })).toBe('2 shared items match "github.com": "GitHub (octo-person)", "notes only". Ask again with one exact name; if two are the same, ask the person to rename one, since only they can sign in to their Bitwarden. (code: shared-login-ambiguous)')
  })

  it("lists what is shared when nothing matches", async () => {
    findSharedLogin.mockResolvedValue({ account: ACCOUNT, candidates: [] })
    listSharedLogins.mockResolvedValue({ account: ACCOUNT, organizations: ORGANIZATIONS, items: LOGINS })
    expect(await tool.handler({ login: "npmjs.com" })).toBe(`No shared item matches "npmjs.com". Shared with ${ACCOUNT}: "GitHub" (github.com), "notes only". If the one you need isn't there, ask the person to share it: only they can sign in to their Bitwarden. (code: shared-login-not-found)`)
    listSharedLogins.mockResolvedValue({ account: ACCOUNT, organizations: ORGANIZATIONS, items: [] })
    expect(await tool.handler({ login: "npmjs.com" })).toMatch(/^No shared item matches "npmjs.com". Nothing is shared with .*\(code: shared-login-not-found\)$/)
  })

  it("passes on the setup instructions and read failures with their codes", async () => {
    listSharedLogins.mockRejectedValueOnce(new SharedLoginsNotSetUpError("slugger", ["ops/bitwarden/slugger/api-key"]))
    expect(await tool.handler({})).toMatch(/^Shared logins aren't set up for slugger: its vault has no ops\/bitwarden\/slugger\/api-key\..*\(code: shared-logins-not-set-up\)$/)
    findSharedLogin.mockRejectedValueOnce(new Error("vault request to /api/sync failed: offline"))
    expect(await tool.handler({ login: "github.com" })).toBe("Shared logins couldn't be read: vault request to /api/sync failed: offline (code: shared-logins-read-failed)")
    listSharedLogins.mockRejectedValueOnce("boom")
    expect(await tool.handler({})).toBe("Shared logins couldn't be read: boom (code: shared-logins-read-failed)")
  })

  it("is for family only", () => {
    expect(guardInvocation("shared_login", {}, { readPaths: new Set(), trustLevel: "family" }).allowed).toBe(true)
    expect(guardInvocation("shared_login", {}, { readPaths: new Set(), trustLevel: "friend" }).allowed).toBe(false)
    const shell = (command: string, trustLevel?: "family" | "friend") => guardInvocation("shell", { command }, { readPaths: new Set(), trustLevel }).allowed
    for (const command of ["ouro vault shared-login --item github.com", "env ~/.ouro-cli/bin/ouro vault shared-login"]) {
      expect([shell(command, "family"), shell(command, "friend"), shell(command)]).toEqual([true, false, false])
    }
  })
})
