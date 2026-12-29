import * as fs from "fs"
import * as os from "os"
import * as path from "path"

import { JSDOM } from "jsdom"
import { beforeEach, describe, expect, it, vi } from "vitest"

const gh = require(path.resolve(__dirname, "../../../scripts/github-owner-browser.cjs"))
const devtools = require(path.resolve(__dirname, "../../../scripts/edge-devtools.cjs"))

beforeEach(() => { vi.spyOn(devtools, "sleep").mockResolvedValue(undefined) })

type Page = { url?: string; user?: string; passwordForm?: boolean; sudo?: boolean; mobileDigits?: string; deviceVerification?: boolean; buttons?: string[]; inputs?: string[]; trouble?: string; text?: string; pressable?: string[]; webauthn?: { onPage: boolean; defined: boolean } }

const passkeyReady: Page = { pressable: ["Sign in with a passkey", "Use a passkey"], webauthn: { onPage: true, defined: true } }
const signedIn: Page = { url: "https://github.com/", user: "owner" }

function fakeEdge(pages: Page[], { made = [{ rpId: "github.com", credentialId: "new" }], closeThrows = false, answer = (_expression: string): unknown => true } = {}) {
  const actions: string[] = []
  const input: Array<[string, Record<string, unknown>]> = []
  const navigations: string[] = []
  const profiles: string[] = []
  let credential: unknown = undefined
  let closed = 0
  const send = async (method: string, params: Record<string, unknown> = {}) => {
    if (method === "Target.createBrowserContext") return { browserContextId: "disposable" }
    if (method === "Target.createTarget") return { targetId: "target" }
    if (method === "Target.attachToTarget") return { sessionId: "session" }
    if (method === "WebAuthn.addVirtualAuthenticator") return { authenticatorId: "key" }
    if (method === "WebAuthn.addCredential") credential = params.credential
    if (method === "WebAuthn.getCredentials") return { credentials: made }
    if (method === "Page.navigate") navigations.push(params.url as string)
    if (/^(Input|Emulation)\./.test(method)) input.push([method, params])
    if (method === "Runtime.evaluate") {
      const expression = params.expression as string
      if (expression === gh.READ_PAGE) {
        const next = pages.shift()
        return { result: { value: next ? { url: "https://github.com/x", user: "", passwordForm: false, sudo: false, mobileDigits: "", deviceVerification: false, buttons: [], inputs: [], trouble: "", text: "", pressable: [], webauthn: { onPage: false, defined: false }, ...next } : undefined } }
      }
      actions.push(expression)
      return { result: { value: answer(expression) } }
    }
    return {}
  }
  return {
    launch: async ({ profile, beforeClose }: { profile: string; beforeClose?: (send: unknown) => Promise<void> }) => { profiles.push(profile); return { send, close: async () => { closed++; await beforeClose?.(send).catch(() => {}); if (closeThrows) throw new Error("socket already gone") } } },
    actions, input, navigations, profiles,
    credential: () => credential,
    closed: () => closed,
  }
}

const passkey = { credentialId: "cred", rpId: "github.com", privateKey: "pk", signCount: 1 }
const owner = (fields: Record<string, unknown> = {}) => async () => ({ username: "owner", password: "pw-secret", passkey, item: {}, ...fields })
const quiet = (said: string[] = []) => ({ wait: async () => {}, say: (line: string) => said.push(line) })

// A shared-passkey resolver like the installed shared-logins module returns: a factory that feature-detects, then
// resolves the one shared passkey with next()/settle() standing in for the counter save and close-time reconcile.
const sharedCredential = { credentialId: "shared", rpId: "github.com", privateKey: "pk", isResidentCredential: true }
const sharedResolver = (over: Record<string, unknown> = {}) => () => async () => ({ username: "owner", credential: sharedCredential, counter: 41, next: async () => 42, settle: async () => {}, ...over })

describe("github owner browser", () => {
  it("signs in with the passkey alone in a fresh profile it deletes afterwards", async () => {
    const edge = fakeEdge([{ passwordForm: true, url: "https://github.com/login", ...passkeyReady }, {}, {}, signedIn])
    const result = await gh.check({ owner: owner(), launch: edge.launch, drive: quiet() })
    expect(result).toBe("signed in to github.com as owner with the passkey alone")
    expect(edge.actions.some((a) => a.includes("Sign in with a passkey"))).toBe(true)
    expect((edge.credential() as { credentialId: string }).credentialId).toBe("cred")
    expect(edge.closed()).toBe(1)
    expect(fs.existsSync(edge.profiles[0])).toBe(false)
  })

  it("refuses to sign in before enrolment, and reports what GitHub said or offered", async () => {
    await expect(gh.check({ owner: owner({ passkey: null }), launch: fakeEdge([]).launch })).rejects.toThrow(/no passkey yet; run enrol first/)
    const refused = fakeEdge([{ trouble: "Incorrect username or password.", url: "https://github.com/session" }])
    await expect(gh.check({ owner: owner(), launch: refused.launch, drive: quiet() })).rejects.toThrow('GitHub said "Incorrect username or password." at https://github.com/session')
    expect(refused.closed()).toBe(1)
    const stuck = fakeEdge([{ buttons: ["Retry"] }])
    await expect(gh.check({ owner: owner(), launch: stuck.launch, drive: { ...quiet(), looks: 1 } })).rejects.toThrow("offering: Retry")
  })

  it("makes a package public through confirm access, and proves it with an anonymous pull", async () => {
    const pulls = [false, false, true]
    const fetch = async () => ({ ok: pulls.shift() })
    const edge = fakeEdge([
      signedIn,
      { sudo: true, ...passkeyReady }, {}, {},
      { buttons: ["Change visibility"] }, {}, {},
      { inputs: ["verify"] }, {}, {},
      { buttons: ["Change visibility"] },
    ])
    const result = await gh.packagePublic("spoonjoy/spoonjoy", { sharedPasskey: sharedResolver(), launch: edge.launch, fetch, drive: quiet() })
    expect(result).toBe("ghcr.io/spoonjoy/spoonjoy is public: an anonymous pull token now comes back")
    expect(edge.navigations).toContain("https://github.com/orgs/spoonjoy/packages/container/spoonjoy/settings")
    expect(edge.actions.some((a) => a.includes('input[name="verify"]') && a.includes('"spoonjoy"'))).toBe(true)
  })

  // GitHub's own settings page, trimmed by hand from the one saved on 2026-12-23: an error box it keeps hidden, a button
  // behind the dialog with nearly the dialog button's words, a delete form with its own "verify" box, and the Public choice,
  // greyed out when the organization doesn't allow it. jsdom has no layout, so visibility here is `hidden`.
  function settingsPage({ errorHidden = true, publicOff = false, publicMissing = false, refuses = "" } = {}) {
    const note = "<small>Setting is disabled by organization administrators.</small>"
    const dom = new JSDOM(`<meta name="user-login" content="owner">
      <div class="flash flash-error"${errorHidden ? " hidden" : ""}>There was an error creating your comment.</div>
      <form action="/orgs/o/packages/container/p/settings/change_visibility" method="post">
        <button type="button" id="open">Change visibility</button>
        <div id="dialog" hidden>
          <button type="button" aria-label="Close"></button>
          ${publicMissing ? "" : `<label><input type="radio" name="visibility" id="visibility_public" value="public"${publicOff ? " disabled" : ""}> Public <p class="note">Make this package visible to anyone.</p> ${publicOff ? note : ""}</label>`}
          <label><input type="radio" name="visibility" id="visibility_private" value="private" checked> Private</label>
          <label><input type="radio" name="visibility" id="visibility_internal" value="internal" disabled> Internal ${note}</label>
          <input type="text" name="verify" id="verify">
          <button type="submit" id="confirm">I understand the consequences, change package visibility</button>
        </div>
      </form>
      <form action="/orgs/o/packages/container/p/settings/delete_package" method="post"><div hidden>
        <input type="text" name="verify"><button type="submit" id="delete">I understand the consequences, delete this package</button>
      </div></form>`, { url: "https://github.com/orgs/o/packages/container/p/settings", runScripts: "outside-only" })
    const { document, HTMLElement, Element } = dom.window
    const shown = (e: Element) => !e.closest("[hidden]")
    Object.defineProperty(HTMLElement.prototype, "innerText", { get(this: HTMLElement) { return this.textContent } })
    Object.defineProperty(HTMLElement.prototype, "offsetParent", { get(this: HTMLElement) { return shown(this) ? document.body : null } })
    Object.assign(Element.prototype, { checkVisibility(this: Element) { return shown(this) } })
    const page = { opened: 0, sent: [] as string[] }
    const dialog = document.getElementById("dialog")!
    const verify = document.querySelector<HTMLInputElement>('input[name="verify"]')!
    document.getElementById("open")!.addEventListener("click", () => { page.opened++; dialog.hidden = false })
    document.addEventListener("submit", (event) => {
      event.preventDefault()
      page.sent.push(`${(event as SubmitEvent).submitter!.id}:${document.querySelector<HTMLInputElement>("input[type=radio]:checked")!.value}:${verify.value}`)
      dialog.hidden = true
      if (refuses) document.querySelector<HTMLElement>(".flash-error")!.replaceWith(Object.assign(document.createElement("div"), { className: "flash flash-error", textContent: refuses }))
    })
    const edge = fakeEdge([])
    const launch = async (options: { profile: string }) => {
      const browser = await edge.launch(options)
      return { ...browser, send: async (method: string, params: Record<string, unknown> = {}) => (method === "Runtime.evaluate" ? { result: { value: dom.window.eval(params.expression as string) } } : browser.send(method, params)) }
    }
    return { page, launch }
  }

  it("makes a package public on a page with a hidden error and two buttons that say change visibility", async () => {
    const { page, launch } = settingsPage()
    const result = await gh.packagePublic("o/p", { sharedPasskey: sharedResolver(), launch, fetch: async () => ({ ok: page.sent.length > 0 }), drive: quiet() })
    expect(result).toContain("ghcr.io/o/p is public")
    expect(page).toEqual({ opened: 1, sent: ["confirm:public:p"] })
  })

  const stopOf = (run: Promise<unknown>) => run.then(() => { throw new Error("it did not stop") }, (error: Error & { page: Record<string, unknown> & { before?: Record<string, unknown> } }) => error)

  it("doesn't press confirm when the organization has Public turned off, and quotes GitHub's note", async () => {
    const { page, launch } = settingsPage({ publicOff: true })
    const stop = await stopOf(gh.packagePublic("o/p", { sharedPasskey: sharedResolver(), launch, fetch: async () => ({ ok: false }), drive: quiet() }))
    expect(stop.message).toContain("Confirm was not pressed, so nothing changed. Public can't be selected: Public Make this package visible to anyone. Setting is disabled by organization administrators.")
    expect(stop.page.text).toContain("Setting is disabled by organization administrators.")
    expect(page).toEqual({ opened: 1, sent: [] })
  })

  it("doesn't press confirm when the dialog has no Public choice", async () => {
    const { page, launch } = settingsPage({ publicMissing: true })
    const stop = await stopOf(gh.packagePublic("o/p", { sharedPasskey: sharedResolver(), launch, fetch: async () => ({ ok: false }), drive: quiet() }))
    expect(stop.message).toContain("the dialog has no Public choice")
    expect(page.sent).toEqual([])
  })

  it("says what GitHub answered after the press, and keeps the page from before and after it", async () => {
    const { page, launch } = settingsPage({ refuses: "You can't change this package." })
    const stop = await stopOf(gh.packagePublic("o/p", { sharedPasskey: sharedResolver(), launch, fetch: async () => ({ ok: false }), drive: quiet() }))
    expect(stop.message).toBe('Confirm was pressed with Public selected, but ghcr.io/o/p still refuses an anonymous pull. GitHub said "You can\'t change this package.".')
    expect(page.sent).toEqual(["confirm:public:p"])
    expect(stop.page.trouble).toBe("You can't change this package.")
    expect(stop.page.before!.inputs).toContain("verify")
  })

  it("stops, changing nothing, on an error a person can see", async () => {
    const { page, launch } = settingsPage({ errorHidden: false })
    await expect(gh.packagePublic("o/p", { sharedPasskey: sharedResolver(), launch, fetch: async () => ({ ok: false }), drive: quiet() })).rejects.toThrow("There was an error creating your comment.")
    expect(page).toEqual({ opened: 0, sent: [] })
  })

  it("saves what the page showed at a stop, readable by this account only, with token-like text blanked", () => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), "stop-test-"))
    const file = gh.saveStop({ steps: ["open dialog"], text: `Danger Zone ghp_${"a1".repeat(18)}` }, dir)
    expect(JSON.parse(fs.readFileSync(file, "utf8"))).toEqual({ steps: ["open dialog"], text: "Danger Zone <blanked>" })
    expect(fs.statSync(file).mode & 0o777).toBe(0o600)
    fs.rmSync(dir, { recursive: true })
  })

  it("says which steps it had taken when GitHub reports an error", async () => {
    const edge = fakeEdge([signedIn, { buttons: ["Change visibility"] }, { trouble: "Not allowed." }])
    await expect(gh.packagePublic("o/p", { sharedPasskey: sharedResolver(), launch: edge.launch, fetch: async () => ({ ok: false }), drive: quiet() })).rejects.toThrow('GitHub said "Not allowed." at https://github.com/x (steps taken on this page: open dialog)')
  })

  it("leaves a public package alone, opening no browser, and rejects a bad name", async () => {
    const edge = fakeEdge([])
    expect(await gh.packagePublic("o/p", { launch: edge.launch, fetch: async () => ({ ok: true }) })).toBe("ghcr.io/o/p is already public")
    expect(edge.profiles).toEqual([]) // the already-public check runs before any sign-in
    expect(() => gh.packagePublic("nope")).toThrow("package-public takes <org>/<name>")
  })

  it("says confirm was pressed when the package still isn't public", async () => {
    const edge = fakeEdge([signedIn, { inputs: ["verify"] }, {}])
    const drive = quiet()
    await expect(gh.packagePublic("o/p", { sharedPasskey: sharedResolver(), launch: edge.launch, fetch: async () => ({ ok: false }), drive })).rejects.toThrow("still refuses an anonymous pull")
  })

  // The pages GitHub showed on 2026-12-23, in order: which account, the code, gh's own approval behind the organizations' sign-on, then done.
  const devicePages: Page[] = [
    signedIn,
    { url: "https://github.com/login/device/select_account", text: "Device Activation\nSigned in as owner", buttons: ["Continue", "Use a different account"] },
    { url: "https://github.com/login/device", inputs: Array.from({ length: 9 }, (_, i) => `user-code-${i}`), buttons: ["Continue"] },
    { url: "https://github.com/login/device/confirmation", buttons: ["Authorize", "Continue"] },
    { url: "https://github.com/login/device/confirmation", buttons: ["Cancel", "Authorize github"] },
    { text: "Congratulations, you're all set!" },
  ]

  it("approves a gh device code: account, code, past single sign-on, then a real pointer press on gh's own button", async () => {
    const edge = fakeEdge([...devicePages], { answer: (e) => (e === gh.FIND_AUTHORIZE ? { x: 30, y: 40 } : true) })
    expect(await gh.approveDevice("abcd-1234", { sharedPasskey: sharedResolver(), launch: edge.launch, drive: quiet() })).toBe("approved gh device code abcd-1234 as owner")
    expect(edge.actions).toContain(gh.typeDeviceCode("ABCD1234"))
    // No scripted click ever names an Authorize button: a bare one starts an organization's single sign-on.
    expect(edge.actions.filter((a) => /authorize/i.test(a))).toEqual([gh.FIND_AUTHORIZE])
    expect(edge.input).toEqual([
      ["Emulation.setFocusEmulationEnabled", { enabled: true }],
      ["Input.dispatchMouseEvent", { type: "mouseMoved", x: 30, y: 40, button: "none", clickCount: 0 }],
      ["Input.dispatchMouseEvent", { type: "mousePressed", x: 30, y: 40, button: "left", clickCount: 1 }],
      ["Input.dispatchMouseEvent", { type: "mouseReleased", x: 30, y: 40, button: "left", clickCount: 1 }],
    ])
  })

  it("presses nothing for a device code when another account is signed in, or when gh's button has gone", async () => {
    const other = fakeEdge([signedIn, { ...devicePages[1], text: "Signed in as owner-two" }])
    await expect(gh.approveDevice("ABCD-1234", { sharedPasskey: sharedResolver(), launch: other.launch, drive: { ...quiet(), looks: 1 } })).rejects.toThrow("select_account")
    expect(other.actions).toEqual([])
    const gone = fakeEdge([signedIn, devicePages[4], devicePages[5]], { answer: () => null })
    await gh.approveDevice("ABCD-1234", { sharedPasskey: sharedResolver(), launch: gone.launch, drive: quiet() })
    expect(gone.input.map(([method]) => method)).toEqual(["Emulation.setFocusEmulationEnabled"])
  })

  it("types a device code by each box's place, whatever their number, and finds only gh's Authorize button", () => {
    const typed = (names: string[]) => {
      const { window } = new JSDOM(names.map((n) => `<input name="${n}">`).join(""), { runScripts: "outside-only" })
      window.eval(gh.typeDeviceCode("ABCD1234"))
      return [...window.document.querySelectorAll("input")].map((b) => b.value).join("")
    }
    const places = (n: number) => Array.from({ length: n }, (_, i) => `user-code-${i}`)
    expect(typed(places(9))).toBe("ABCD-1234")
    expect(typed(places(9).filter((n) => n !== "user-code-4"))).toBe("ABCD1234")
    expect(typed(places(8))).toBe("ABCD1234")
    expect(typed(["user-code"])).toBe("ABCD-1234")
    expect(() => gh.approveDevice("123")).toThrow("8-character code")

    const find = (html: string) => {
      const { window } = new JSDOM(html, { runScripts: "outside-only" })
      // jsdom lays nothing out, so say each element is shown and where.
      Object.defineProperty(window.HTMLElement.prototype, "offsetParent", { get: () => window.document.body })
      window.HTMLElement.prototype.scrollIntoView = () => {}
      window.HTMLElement.prototype.getBoundingClientRect = () => ({ x: 10, y: 20, width: 40, height: 10 }) as DOMRect
      return window.eval(gh.FIND_AUTHORIZE)
    }
    expect(find('<input type="submit" value="Authorize"><input type="submit" value="Authorize github">')).toEqual({ x: 30, y: 25 })
    expect(find("<button>Authorize</button>")).toBeNull()
  })

  it("enrols: password, prints the GitHub Mobile digits once, adds and names the passkey, keeps it in the vault", async () => {
    const said: string[] = []
    const stored: unknown[] = []
    const edge = fakeEdge([
      { passwordForm: true },
      { url: "https://github.com/sessions/two-factor/mobile", mobileDigits: "42" }, { url: "https://github.com/sessions/two-factor/mobile", mobileDigits: "42" },
      signedIn,
      { buttons: ["Add a passkey"] }, {}, {},
      { inputs: ["nickname"] }, {}, {},
      { text: "Passkeys\nslugger-agent-key" },
    ])
    const result = await gh.enrol({ owner: owner({ passkey: null }), launch: edge.launch, store: async (_who: unknown, made: unknown) => { stored.push(made) }, drive: quiet(said) })
    expect(result).toBe("passkey slugger-agent-key added to github.com/owner and kept at vault:slugger:ops/github/arimendelow")
    expect(said).toEqual(["On GitHub Mobile, approve the sign-in by picking 42.", "Signed in. Adding the passkey."])
    expect(edge.actions.some((a) => a.includes('"pw-secret"'))).toBe(true)
    expect(edge.actions.some((a) => a.includes('"slugger-agent-key"'))).toBe(true)
    expect(edge.credential()).toBeUndefined()
    expect(stored).toEqual([{ rpId: "github.com", credentialId: "new" }])
  })

  it("enrol says what the second-factor page asks when it shows no digits, and stops on the cases it can't answer", async () => {
    const said: string[] = []
    const twoFactor = fakeEdge([{ url: "https://github.com/sessions/two-factor/webauthn", text: "Two-factor authentication\nUse your passkey" }, signedIn, { sudo: true }])
    await expect(gh.enrol({ owner: owner(), launch: twoFactor.launch, store: async () => {}, drive: quiet(said) })).rejects.toThrow("confirm access right after sign-in")
    expect(said[0]).toBe("GitHub asks for a second factor: Two-factor authentication / Use your passkey")
    await expect(gh.enrol({ owner: owner(), launch: fakeEdge([{ deviceVerification: true }]).launch, drive: quiet() })).rejects.toThrow("emailed device verification code")
    await expect(gh.enrol({ owner: owner({ password: "" }), launch: fakeEdge([]).launch })).rejects.toThrow("needs a password field")
    const noKey = fakeEdge([signedIn, { text: "slugger-agent-key" }], { made: [] })
    await expect(gh.enrol({ owner: owner(), launch: noKey.launch, drive: quiet() })).rejects.toThrow("holds no github.com credential")
  })

  it("reads the owner's item from Slugger's vault and adds the passkey without losing other fields", async () => {
    const item = { schemaVersion: 1, publicFields: { username: "owner" }, secretFields: { password: "pw", recoveryCodes: "a b" } }
    const writes: Array<[string, { password: string }]> = []
    const vault = () => ({ getRawSecret: async () => JSON.stringify(item), store: async (domain: string, data: { password: string }) => { writes.push([domain, data]) } })
    const who = await gh.readOwner({ vault })
    expect(who).toMatchObject({ username: "owner", password: "pw", passkey: null })
    await gh.storePasskey(who, passkey, { vault, now: () => new Date("2026-12-21T00:00:00Z") })
    const written = JSON.parse(writes[0][1].password)
    expect(writes[0][0]).toBe("ops/github/arimendelow")
    expect(written.secretFields).toEqual({ password: "pw", recoveryCodes: "a b", passkey: JSON.stringify(passkey) })
    expect(written.updatedAt).toBe("2026-12-21T00:00:00.000Z")
    expect((await gh.readOwner({ vault: () => ({ getRawSecret: async () => JSON.stringify(written) }) })).passkey).toEqual(passkey)
    await expect(gh.readOwner({ vault: () => ({ getRawSecret: async () => JSON.stringify({ secretFields: {} }) }) })).rejects.toThrow("needs a public username field")
  })

  it("names what isn't JSON in the vault without quoting it", async () => {
    const vault = (text: string) => () => ({ getRawSecret: async () => text })
    await expect(gh.readOwner({ vault: vault("sk-made-up-key") })).rejects.toThrow(/^vault:slugger:ops\/github\/arimendelow is not valid JSON$/)
    await expect(gh.readOwner({ vault: vault(JSON.stringify({ publicFields: { username: "owner" }, secretFields: { passkey: "sk-made-up-key" } })) }))
      .rejects.toThrow(/^vault:slugger:ops\/github\/arimendelow field passkey is not valid JSON$/)
  })

  it("names its commands when given an unknown one", async () => {
    await expect(gh.main(["nope"])).rejects.toThrow("usage: github-owner-browser.cjs enrol | check")
  })
})

describe("github owner browser, shared sign-in", () => {
  it("stops before opening a browser when the installed CLI has no shared sign-in", async () => {
    const edge = fakeEdge([])
    const sharedPasskey = () => { throw new Error("the installed Ouro CLI has no shared-passkey sign-in (update it with `ouro self-update`, then try again)") }
    await expect(gh.withSharedTab(async () => "ran", { sharedPasskey, launch: edge.launch })).rejects.toThrow("no shared-passkey sign-in")
    expect(edge.profiles).toEqual([])
  })

  it("refuses before opening a browser when the shared passkey can't be used", async () => {
    const edge = fakeEdge([])
    const sharedPasskey = () => async () => { throw new Error("the shared passkey for github.com has counter 0; the owner's own copy counts from there, so raising it could lock the owner out — refusing") }
    await expect(gh.withSharedTab(async () => "ran", { sharedPasskey, launch: edge.launch })).rejects.toThrow("counter 0")
    expect(edge.profiles).toEqual([])
  })

  it("asks for a username on the shared item when it has none, before opening a browser", async () => {
    const edge = fakeEdge([])
    await expect(gh.withSharedTab(async () => "ran", { sharedPasskey: sharedResolver({ username: undefined }), launch: edge.launch })).rejects.toThrow("has no username")
    expect(edge.profiles).toEqual([])
  })

  it("raises the vault to the key's final count before closing, even when the run fails", async () => {
    const edge = fakeEdge([], { made: [{ rpId: "github.com", credentialId: "shared", signCount: 77 }] })
    const settled: number[] = []
    const sharedPasskey = sharedResolver({ settle: async (n: number) => { settled.push(n) } })
    await expect(gh.withSharedTab(async () => { throw new Error("flow blew up") }, { sharedPasskey, launch: edge.launch })).rejects.toThrow("flow blew up")
    expect(settled).toEqual([77]) // the count the key reached is saved before the browser closes
    expect(edge.closed()).toBe(1)
  })

  it("reports a failed settle with the count reached, without hiding the run's own error", async () => {
    const edge = fakeEdge([], { made: [{ rpId: "github.com", credentialId: "shared", signCount: 88 }] })
    const said: string[] = []
    const sharedPasskey = sharedResolver({ settle: async () => { throw new Error("vault refused the settle") } })
    await expect(gh.withSharedTab(async () => { throw new Error("flow blew up") }, { sharedPasskey, launch: edge.launch, say: (l: string) => said.push(l) }))
      .rejects.toThrow("flow blew up") // the run's own error still wins
    expect(said.some((l) => l.includes("88") && l.includes("vault refused the settle"))).toBe(true) // but the settle failure is reported
    expect(edge.closed()).toBe(1)
  })

  it("fails loudly when the run worked but the final count could not be settled", async () => {
    const edge = fakeEdge([], { made: [{ rpId: "github.com", credentialId: "shared", signCount: 88 }] })
    const said: string[] = []
    const sharedPasskey = sharedResolver({ settle: async () => { throw new Error("vault refused the settle") } })
    await expect(gh.withSharedTab(async () => "worked", { sharedPasskey, launch: edge.launch, say: (l: string) => said.push(l) }))
      .rejects.toThrow("vault refused the settle")
    expect(said.some((l) => l.includes("88"))).toBe(true)
    expect(edge.closed()).toBe(1)
  })

  it("still deletes the profile and surfaces the run's error when the browser won't close", async () => {
    const edge = fakeEdge([], { made: [{ rpId: "github.com", credentialId: "shared", signCount: 88 }], closeThrows: true })
    const sharedPasskey = sharedResolver()
    await expect(gh.withSharedTab(async () => { throw new Error("flow blew up") }, { sharedPasskey, launch: edge.launch }))
      .rejects.toThrow("flow blew up") // not "socket already gone": a close failure never masks the run's error
    expect(fs.existsSync(edge.profiles[0])).toBe(false) // the temp profile is removed even though close threw
  })

  it("keeps warning when deletion permanently fails or absence cannot be verified", async () => {
    const profile = fs.mkdtempSync(path.join(os.tmpdir(), "cleanup-failure-"))
    const neighbor = fs.mkdtempSync(path.join(os.tmpdir(), "cleanup-neighbor-"))
    const said: string[] = []
    const rm = vi.fn(async (p: string) => { expect(p).toBe(profile); throw new Error("ENOTEMPTY: directory not empty") })
    try {
      await gh.removeProfile(profile, (l: string) => said.push(l), { rm, wait: async () => {} })
      expect(rm.mock.calls.length).toBeGreaterThan(5)
      expect(said).toEqual([expect.stringContaining(`at ${profile}; it may hold a signed-in GitHub session -- delete it by hand`)])
      expect(fs.existsSync(neighbor)).toBe(true)
      said.length = 0
      await gh.removeProfile(profile, (l: string) => said.push(l), { rm: async () => {}, stat: async () => { throw Object.assign(new Error("denied"), { code: "EACCES" }) }, wait: async () => {} })
      expect(said).toEqual([expect.stringContaining("denied")])
      await expect(gh.removeProfile(profile, () => { throw new Error("output gone") }, { rm, wait: async () => {} })).resolves.toBeUndefined()
    } finally {
      fs.rmSync(profile, { recursive: true, force: true })
      fs.rmSync(neighbor, { recursive: true, force: true })
    }
  })

  it("removes a profile recreated by a late writer and verifies absence instead of trusting rm", async () => {
    const profile = fs.mkdtempSync(path.join(os.tmpdir(), "cleanup-delayed-"))
    const said: string[] = []
    let removes = 0
    let elapsed = 0
    const writes = [500, 11000]
    await gh.removeProfile(profile, (l: string) => said.push(l), {
      rm: async (p: string, options: fs.RmOptions) => { removes++; await fs.promises.rm(p, options) },
      wait: async (milliseconds: number) => {
        elapsed += milliseconds
        if (writes.length && elapsed >= writes[0]) {
          writes.shift()
          fs.mkdirSync(profile, { recursive: true })
          fs.writeFileSync(path.join(profile, "fictional-helper-note.txt"), "not authentication")
        }
      },
    })
    expect(removes).toBeGreaterThanOrEqual(2)
    expect(writes).toEqual([])
    expect(fs.existsSync(profile)).toBe(false)
    expect(said).toEqual([])
  })

  it.each(["owner", "shared"])("cleans up %s profiles after partial launch and tab initialization failures", async (entry) => {
    const profilePaths: string[] = []
    const invoke = (launch: unknown) => entry === "owner"
      ? gh.withOwnerTab(async () => "unused", { owner: owner(), launch })
      : gh.withSharedTab(async () => "unused", { sharedPasskey: sharedResolver(), launch })
    await expect(invoke(async ({ profile }: { profile: string }) => {
      profilePaths.push(profile)
      fs.writeFileSync(path.join(profile, "partial-startup.txt"), "fictional")
      throw new Error("launch failed")
    })).rejects.toThrow("launch failed")
    let closed = false
    await expect(invoke(async ({ profile }: { profile: string }) => {
      profilePaths.push(profile)
      return { send: async (method: string) => {
        if (method === "Target.createBrowserContext") return { browserContextId: "disposable" }
        throw new Error("tab failed")
      }, close: async () => { closed = true } }
    })).rejects.toThrow("tab failed")
    expect(closed).toBe(true)
    expect(profilePaths.every((p) => !fs.existsSync(p))).toBe(true)
  })

  it.each(["owner", "shared"])("refuses a %s browser that cannot create an off-the-record context", async (entry) => {
    let profilePath = ""
    let closed = false
    const run = vi.fn()
    const launch = async ({ profile }: { profile: string }) => {
      profilePath = profile
      return { send: async () => ({}), close: async () => { closed = true } }
    }
    const options = { owner: owner(), sharedPasskey: sharedResolver(), launch }
    const result = entry === "owner" ? gh.withOwnerTab(run, options) : gh.withSharedTab(run, options)
    await expect(result).rejects.toThrow("Edge did not create a disposable browser context")
    expect(run).not.toHaveBeenCalled()
    expect(closed).toBe(true)
    expect(fs.existsSync(profilePath)).toBe(false)
  })

  it.each(["owner", "shared"])("forgets the %s sign-in before close, even after a failed operation with undeletable data", async (entry) => {
    for (const fails of [false, true]) {
      const said: string[] = []
      const calls: string[] = []
      const cookies = [
        { name: "fictional_login", domain: ".github.com", path: "/" },
        { name: "fictional_subdomain", domain: "api.github.com", path: "/" },
        { name: "unrelated", domain: "notgithub.com", path: "/" },
      ]
      let profilePath = ""
      const fake = fakeEdge([])
      const launch = async ({ profile, beforeClose }: { profile: string; beforeClose: (send: unknown) => Promise<void> }) => {
        profilePath = profile
        const browser = await fake.launch({ profile })
        return { ...browser, close: async () => {
          await beforeClose(async (method: string, params?: { browserContextId: string }) => {
            calls.push(method)
            expect(method).toBe("Target.disposeBrowserContext")
            expect(params).toEqual({ browserContextId: "disposable" })
            cookies.length = 0
            return {}
          })
          calls.push("closed")
        } }
      }
      const cleanup = (profile: string, say: (line: string) => void) => gh.removeProfile(profile, say, {
        rm: async () => { throw new Error("fixture deletion refused") }, wait: async () => {},
      })
      const options = { owner: owner(), sharedPasskey: sharedResolver(), launch, cleanup, say: (line: string) => said.push(line) }
      const run = async () => { if (fails) throw new Error("flow failed"); return "worked" }
      try {
        const result = entry === "owner" ? gh.withOwnerTab(run, options) : gh.withSharedTab(run, options)
        if (fails) await expect(result).rejects.toThrow("flow failed")
        else await expect(result).resolves.toBe("worked")
        expect(calls).toEqual(["Target.disposeBrowserContext", "closed"])
        expect(cookies).toEqual([])
        expect(fs.existsSync(profilePath)).toBe(true)
        expect(said).toEqual([expect.stringContaining("delete it by hand")])
      } finally {
        fs.rmSync(profilePath, { recursive: true, force: true })
      }
    }
  })

  it.each(["owner", "shared"])("preserves the %s operation error and warning when forgetting and deletion both fail", async (entry) => {
    let profilePath = ""
    const said: string[] = []
    const fake = fakeEdge([])
    const launch = async ({ profile, beforeClose }: { profile: string; beforeClose: (send: unknown) => Promise<void> }) => {
      profilePath = profile
      const browser = await fake.launch({ profile })
      return { ...browser, close: async () => {
        await beforeClose(async () => { throw new Error("DevTools unavailable") }).catch(() => {})
        throw new Error("browser already gone")
      } }
    }
    const cleanup = (profile: string, say: (line: string) => void) => gh.removeProfile(profile, say, {
      rm: async () => { throw new Error("fictional deletion failure") }, wait: async () => {},
    })

    const options = { owner: owner(), sharedPasskey: sharedResolver(), launch, cleanup, say: (line: string) => said.push(line) }
    const run = async () => { throw new Error("original operation error") }
    try {
      const result = entry === "owner" ? gh.withOwnerTab(run, options) : gh.withSharedTab(run, options)
      await expect(result).rejects.toThrow("original operation error")
      expect(said).toEqual([expect.stringContaining("may hold a signed-in GitHub session -- delete it by hand")])
    } finally {
      fs.rmSync(profilePath, { recursive: true, force: true })
    }
  })

  it("does not press the passkey, and still cleans up, when the shared count won't save", async () => {
    const edge = fakeEdge([{ passwordForm: true, url: "https://github.com/login", ...passkeyReady }])
    const sharedPasskey = sharedResolver({ next: async () => { throw new Error("the save did not land") } })
    await expect(gh.packagePublic("o/p", { sharedPasskey, launch: edge.launch, fetch: async () => ({ ok: false }), drive: quiet() })).rejects.toThrow("the save did not land")
    expect(edge.actions.some((a) => a.includes("Sign in with a passkey"))).toBe(false)
    expect(edge.closed()).toBe(1)
    expect(fs.existsSync(edge.profiles[0])).toBe(false)
  })

  // GitHub's sign-in page as it loads on a busy Mac: the form first, then the passkey button, then the script behind it.
  // Each look at the page moves it on one stage, and the key signs only when the button is pressed with the script there.
  function slowPage({ form = "password", buttonAt = 3, scriptAt = 5, signs = true, accepts = true, countFails = false, answerAfter = 0, goes = false, signsInSave = false } = {}) {
    const dom = new JSDOM(form === "password" ? '<input name="login"><input name="password">' : "<h1>Confirm access</h1>", { url: "https://github.com/login", runScripts: "outside-only" })
    const { document, HTMLElement } = dom.window
    Object.defineProperty(HTMLElement.prototype, "innerText", { get(this: HTMLElement) { return this.textContent } })
    Object.defineProperty(HTMLElement.prototype, "offsetParent", { get: () => document.body })
    const seen = { looks: 0, pressedAt: 0, presses: 0, saved: 0, settled: [] as number[] }
    let held: { credentialId: string; signCount: number } | undefined
    const signedInPage = () => {
      document.head.innerHTML = '<meta name="user-login" content="owner">'
      dom.reconfigure({ url: "https://github.com/" })
      document.body.innerHTML = "<p>Congratulations, you're all set!</p>"
    }
    const addButton = () => {
      const button = Object.assign(document.createElement("button"), { textContent: form === "password" ? "Sign in with a passkey" : "Use passkey" })
      button.addEventListener("click", () => {
        seen.presses++
        seen.pressedAt = seen.looks
        if (!signs || (form === "password" && !dom.window.customElements.get("webauthn-get"))) return
        held!.signCount++
        if (accepts && !answerAfter) signedInPage()
      })
      const host = form === "password" ? document.createElement("webauthn-get") : document.createElement("div")
      host.append(button)
      document.body.append(host)
    }
    const send = async (method: string, params: Record<string, any> = {}) => {
      if (method === "Target.createBrowserContext") return { browserContextId: "disposable" }
      if (method === "Target.createTarget") return { targetId: "target" }
      if (method === "Target.attachToTarget") return { sessionId: "session" }
      if (method === "WebAuthn.addVirtualAuthenticator") return { authenticatorId: "key" }
      if (method === "WebAuthn.addCredential") held = { ...params.credential }
      if (method === "WebAuthn.getCredentials") {
        if (countFails && seen.presses) throw new Error("key unplugged")
        return { credentials: held ? [held] : [] }
      }
      if (method !== "Runtime.evaluate") return {}
      if (params.expression === gh.READ_PAGE) {
        seen.looks++
        if (seen.looks === buttonAt) addButton()
        if (seen.looks === answerAfter) signedInPage()
        if (seen.looks === scriptAt) dom.window.eval('customElements.define("webauthn-get", class extends HTMLElement {})')
      }
      return { result: { value: dom.window.eval(params.expression) } }
    }
    const sharedPasskey = sharedResolver({ next: async () => { if (seen.presses && goes) document.querySelector("button")!.remove(); if (seen.presses && signsInSave) held!.signCount++; return 42 + seen.saved++ }, settle: async (n: number) => { seen.settled.push(n) } })
    const signIn = (looks = 12) => gh.approveDevice("ABCD-1234", { sharedPasskey, launch: async () => ({ send, close: async () => {} }), drive: { ...quiet(), looks } })
    return { seen, signIn }
  }

  it("waits for a late passkey button and its script, then presses once and saves one count", async () => {
    const { seen, signIn } = slowPage()
    await signIn()
    expect(seen).toMatchObject({ presses: 1, saved: 1, settled: [42] })
  })

  it("saves no count, and says the passkey was not pressed, when the button never works", async () => {
    for (const late of [{ buttonAt: 999 }, { scriptAt: 999 }]) {
      const { seen, signIn } = slowPage(late)
      await expect(signIn()).rejects.toThrow("The passkey was not pressed: GitHub's button for it was not ready")
      expect(seen).toMatchObject({ presses: 0, saved: 0, settled: [] })
    }
  })

  it("says at a stop whether the pressed passkey signed", async () => {
    await expect(slowPage({ accepts: false }).signIn(6)).rejects.toThrow("The passkey was pressed and signed")
    const unsigned = slowPage({ signs: false })
    await expect(unsigned.signIn(6)).rejects.toThrow("The passkey was pressed but did not sign")
    expect(unsigned.seen.looks - unsigned.seen.pressedAt).toBeGreaterThanOrEqual(3) // never judged right after a press
    await expect(slowPage({ countFails: true, accepts: false }).signIn(6)).rejects.toThrow("whether it signed could not be read")
  })

  it("doesn't press again while GitHub is slow to answer a key that signed", async () => {
    const { seen, signIn } = slowPage({ answerAfter: 20 })
    await signIn(30)
    expect(seen).toMatchObject({ presses: 1, saved: 1, settled: [42] })
  })

  it("gives a very late button its own time, and a press on the last look time to be answered", async () => {
    const { seen, signIn } = slowPage({ buttonAt: 60, scriptAt: 61, answerAfter: 75 })
    await signIn(1)
    expect(seen).toMatchObject({ presses: 1, saved: 1 })
  })

  it("doesn't call an earlier press no press when the button goes before the next one", async () => {
    await expect(slowPage({ signs: false, goes: true }).signIn()).rejects.toThrow("The passkey was pressed and had not signed by the time it was to be pressed again, when its button had gone")
  })

  it("doesn't press again when the key signs while the next count is being saved", async () => {
    const { seen, signIn } = slowPage({ signs: false, signsInSave: true })
    await expect(signIn()).rejects.toThrow("The passkey was pressed and signed")
    expect(seen).toMatchObject({ presses: 1, saved: 2 })
  })

  it("doesn't blame a button that was ready when GitHub's own error stopped the sign-in", async () => {
    const edge = fakeEdge([{ passwordForm: true, ...passkeyReady, trouble: "Too many attempts." }])
    await expect(gh.check({ owner: owner(), launch: edge.launch, drive: quiet() })).rejects.toThrow(/Too many attempts.*The passkey was not pressed$/)
  })

  it("answers confirm access once its button is there, without waiting for a script the page doesn't use", async () => {
    const { seen, signIn } = slowPage({ form: "sudo", scriptAt: 999 })
    await signIn()
    expect(seen).toMatchObject({ presses: 1, saved: 1, settled: [42] })
  })

  it("says so when the button goes while the count is being saved", async () => {
    const edge = fakeEdge([{ passwordForm: true, ...passkeyReady }], { answer: () => false })
    await expect(gh.check({ owner: owner(), launch: edge.launch, drive: { ...quiet(), looks: 1 } })).rejects.toThrow("had gone by the time the key was ready")
  })
})
