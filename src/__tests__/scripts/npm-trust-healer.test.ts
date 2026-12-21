import { EventEmitter } from "events"
import * as fs from "fs"
import * as path from "path"

import { afterEach, describe, expect, it, vi } from "vitest"

const { heal, installHealer, signInNpm, TRUST_ALARM_TITLE } = require(path.resolve(__dirname, "../../../scripts/npm-trusted-publishers.cjs"))
const { forgetNpmSession, openOwnerBrowser, readOwner } = require(path.resolve(__dirname, "../../../scripts/npm-owner-browser.cjs"))

type Page = { url?: string; signIn?: boolean; key?: boolean; done?: boolean; trouble?: string; shows?: string; botCheck?: boolean }

function fakeEdge(pages: Page[]) {
  const actions: string[] = []
  const navigations: string[] = []
  let credential: { signCount: number } | null = null
  let closed = 0
  const send = async (method: string, params: Record<string, unknown> = {}) => {
    if (method === "Target.createTarget") return { targetId: "target" }
    if (method === "Target.attachToTarget") return { sessionId: "session" }
    if (method === "WebAuthn.addVirtualAuthenticator") return { authenticatorId: "key" }
    if (method === "WebAuthn.addCredential") credential = params.credential as { signCount: number }
    if (method === "Page.navigate") navigations.push(params.url as string)
    if (method === "Runtime.evaluate") {
      const expression = params.expression as string
      if (expression.includes("botCheck:")) {
        const next = pages.shift()
        return { result: { value: next ? { url: "https://www.npmjs.com/x?next=y", signIn: false, key: false, done: false, trouble: "", shows: "", botCheck: false, ...next } : undefined } }
      }
      actions.push(expression)
      return { result: {} }
    }
    return {}
  }
  return {
    launch: async () => ({ send, close: async () => { closed++ } }),
    actions,
    navigations,
    credential: () => credential,
    closed: () => closed,
  }
}

const owner = async () => ({ username: "owner", password: "pw-secret", securityKey: { credentialId: "cred", signCount: 3 } })
const noWait = async () => {}

describe("npm owner browser", () => {
  it("signs in with the vault's password, answers 2FA with the key and skips 2FA for five minutes", async () => {
    const edge = fakeEdge([{ signIn: true }, { key: true }, { key: true }, { done: true }])
    const browser = await openOwnerBrowser({ launch: edge.launch, owner, wait: noWait })
    await browser.approve("https://www.npmjs.com/login?next=/login/cli/1")
    expect(edge.navigations).toEqual(["https://www.npmjs.com/login?next=/login/cli/1"])
    expect(edge.actions[0]).toContain("pw-secret")
    expect(edge.actions[1]).toContain("didOptForCooldown")
    // The second key page comes before the first press could land, so it doesn't press again.
    expect(edge.actions).toHaveLength(2)
    expect(edge.credential()!.signCount).toBeGreaterThan(1_700_000_000)
    await browser.close()
    expect(edge.closed()).toBe(1)
  })

  it("opens the link again when npm's page reports an error, and gives up after three tries", async () => {
    const recovered = fakeEdge([{}, { trouble: "error loading page" }, { done: true }])
    await (await openOwnerBrowser({ launch: recovered.launch, owner, wait: noWait })).approve("https://www.npmjs.com/auth/cli/2")
    expect(recovered.navigations).toHaveLength(2)

    const stuck = fakeEdge([{ shows: "Verifying..." }, { shows: "Verifying..." }, { shows: "Verifying..." }])
    const browser = await openOwnerBrowser({ launch: stuck.launch, owner, wait: noWait, steps: 1 })
    await expect(browser.approve("https://www.npmjs.com/auth/cli/3")).rejects.toThrow("the page stayed at https://www.npmjs.com/x, offering: Verifying...")
    expect(stuck.navigations).toHaveLength(3)

    const blank = fakeEdge([])
    await expect((await openOwnerBrowser({ launch: blank.launch, owner, wait: noWait, steps: 1 })).approve("https://www.npmjs.com/auth/cli/4"))
      .rejects.toThrow("the page stayed at https://www.npmjs.com/auth/cli/4, offering: nothing")
  })

  it("stops at npm's bot check at once instead of pressing on", async () => {
    const edge = fakeEdge([{ botCheck: true }, { botCheck: true }])
    const browser = await openOwnerBrowser({ launch: edge.launch, owner, wait: noWait, steps: 2 })
    await expect(browser.approve("https://www.npmjs.com/login")).rejects.toThrow("npm's bot check held the sign-in")
    expect(edge.navigations).toHaveLength(1)
  })

  it("closes Edge when setting up the key fails", async () => {
    let closed = 0
    const launch = async () => ({ send: async () => { throw new Error("Target.createTarget: no") }, close: async () => { closed++ } })
    await expect(openOwnerBrowser({ launch, owner, wait: noWait })).rejects.toThrow("no")
    expect(closed).toBe(1)
  })

  it("reads the owner's sign-in from Slugger's vault item", async () => {
    const item = (secretFields: Record<string, string>) => ({
      getCredentialStore: (agent: string) => ({
        getRawSecret: async (name: string, field: string) => {
          expect([agent, name, field]).toEqual(["slugger", "ops/npm/arimendelow", "password"])
          return JSON.stringify({ publicFields: { username: "arimendelow" }, secretFields })
        },
      }),
    })
    await expect(readOwner({ load: () => item({ password: "pw", securityKey: JSON.stringify({ credentialId: "c" }) }) }))
      .resolves.toEqual({ username: "arimendelow", password: "pw", securityKey: { credentialId: "c" } })
    await expect(readOwner({ load: () => item({ password: "pw" }) })).rejects.toThrow("needs password and securityKey fields")
  })
})

describe("npm trust healer", () => {
  const saved = { userconfig: process.env.npm_config_userconfig, cache: process.env.npm_config_cache }
  afterEach(() => {
    vi.unstubAllGlobals()
    for (const [key, value] of [["npm_config_userconfig", saved.userconfig], ["npm_config_cache", saved.cache]] as const) {
      if (value === undefined) delete process.env[key]
      else process.env[key] = value
    }
  })

  const alarm = (comments: { body: string }[] = []) => ({
    number: 7,
    title: TRUST_ALARM_TITLE,
    body: "npm refused this workflow's trusted-publishing token exchange: https://github.com/ourostack/ouroboros/actions/runs/111",
    comments: [{ body: "Refused again: https://github.com/ourostack/ouroboros/actions/runs/222" }, ...comments],
  })

  const checkStep = (conclusion: string) => ({ name: "Check npm still trusts this workflow to publish", status: "completed", conclusion })
  function fakeGh(issues: unknown[], { check = "success", rerunFails = [] as string[], views = [] as unknown[] } = {}) {
    const calls: string[][] = []
    const gh = (args: string[]) => {
      calls.push(args)
      if (args[0] === "issue" && args[1] === "list") return { status: 0, stdout: JSON.stringify(issues), output: "" }
      if (args[0] === "run" && args[1] === "rerun") return { status: rerunFails.includes(args[2]) ? 1 : 0, stdout: "", output: "" }
      if (args[0] === "run" && args[1] === "view") {
        const view = views.length ? views.shift() : { jobs: [{ steps: [checkStep(check)] }] }
        return view === "gh down" ? { status: 1, stdout: "", output: "down" } : { status: 0, stdout: JSON.stringify(view), output: "" }
      }
      return { status: 0, stdout: "", output: "" }
    }
    return { gh, calls }
  }

  function fakeBrowser() {
    const approved: string[] = []
    let closed = 0
    return { open: async () => ({ approve: async (url: string) => { approved.push(url) }, close: async () => { closed++ } }), approved, closed: () => closed }
  }

  it("does nothing while no alarm is open", async () => {
    const { gh } = fakeGh([])
    const logs: string[] = []
    const openBrowser = vi.fn()
    await expect(heal({ gh, openBrowser, log: (line: string) => logs.push(line) })).resolves.toBe(0)
    expect(openBrowser).not.toHaveBeenCalled()
    expect(logs).toEqual(["npm trusted publishing: no open alarm, nothing to repair"])
  })

  it("repairs with the owner's browser, re-runs the latest refused run and closes the alarm", async () => {
    vi.stubGlobal("fetch", async () => ({ status: 200, json: async () => ({ token: "otp-from-npm" }) }))
    const { gh, calls } = fakeGh([alarm()])
    const browser = fakeBrowser()
    let scratch = ""
    const repair = async ({ approve }: { approve: (request: { authUrl: string; doneUrl: string }) => Promise<string> }) => {
      scratch = path.dirname(process.env.npm_config_userconfig!)
      expect(fs.existsSync(scratch)).toBe(true)
      expect(await approve({ authUrl: "https://www.npmjs.com/auth/cli/9", doneUrl: "https://registry.npmjs.org/done/9" })).toBe("otp-from-npm")
    }
    const signIn = vi.fn(async () => {})
    const logs: string[] = []
    await expect(heal({ gh, openBrowser: browser.open, signIn, repair, pause: noWait, log: (line: string) => logs.push(line) })).resolves.toBe(0)
    expect(signIn).toHaveBeenCalledOnce()
    expect(browser.approved).toEqual(["https://www.npmjs.com/auth/cli/9"])
    expect(browser.closed()).toBe(1)
    expect(fs.existsSync(scratch)).toBe(false)
    expect(calls.slice(1).map((args) => args.slice(0, 3))).toEqual([
      ["run", "rerun", "111"], ["run", "rerun", "222"], ["run", "view", "111"], ["run", "view", "222"], ["issue", "close", "7"],
    ])
    expect(logs.at(-1)).toBe("npm trusted publishing: repaired, npm accepted the re-run of 111, 222, alarm #7 closed")
  })

  it("waits for the re-run's trust check, not the whole run", async () => {
    const queued = { jobs: [{ steps: [{ name: "Check npm still trusts this workflow to publish", status: "queued" }] }] }
    const { gh, calls } = fakeGh([alarm()], { rerunFails: ["111"], views: ["gh down", queued, { jobs: [{ steps: [checkStep("success")] }, { steps: [{ name: "test", status: "completed", conclusion: "failure" }] }] }] })
    await expect(heal({ gh, openBrowser: fakeBrowser().open, signIn: async () => {}, repair: async () => {}, pause: noWait, log: () => {} })).resolves.toBe(0)
    expect(calls.filter((args) => args[1] === "view")).toHaveLength(3)
    expect(calls.at(-1)!.slice(0, 3)).toEqual(["issue", "close", "7"])
  })

  it("says on the alarm when npm still refuses after the repair, and closes when nothing can be re-run", async () => {
    const refused = fakeGh([alarm()], { check: "failure" })
    await expect(heal({ gh: refused.gh, openBrowser: fakeBrowser().open, signIn: async () => {}, repair: async () => {}, pause: noWait, log: () => {} }))
      .rejects.toThrow("npm still refused after the repair (re-runs 111, 222)")
    expect(refused.calls.at(-1)![4]).toContain("trust check: failure, failure")

    const unfinished = fakeGh([alarm()], { views: Array(120).fill({ jobs: [] }) })
    await expect(heal({ gh: unfinished.gh, openBrowser: fakeBrowser().open, signIn: async () => {}, repair: async () => {}, pause: noWait, log: () => {} }))
      .rejects.toThrow("npm still refused")
    expect(unfinished.calls.at(-1)![4]).toContain("did not finish")

    const stale = fakeGh([alarm()], { rerunFails: ["111", "222"] })
    await expect(heal({ gh: stale.gh, openBrowser: fakeBrowser().open, signIn: async () => {}, repair: async () => {}, pause: noWait, log: () => {} })).resolves.toBe(0)
    expect(stale.calls.at(-1)!.slice(0, 3)).toEqual(["issue", "close", "7"])
    expect(stale.calls.at(-1)![4]).toContain("No refused run could be re-run (111, 222)")
  })

  it("stops a repair that runs past its deadline", async () => {
    const { gh } = fakeGh([alarm()])
    const browser = fakeBrowser()
    await expect(heal({ gh, openBrowser: browser.open, signIn: () => new Promise(() => {}), deadlineMs: 5, log: () => {} }))
      .rejects.toThrow("the repair took more than")
    expect(browser.closed()).toBe(1)
  })

  it("says why on the alarm once when it can't repair, and leaves nothing signed in", async () => {
    const reason = "npm's bot check held the sign-in for a minute."
    const failing = { gh: fakeGh([alarm()]), browser: fakeBrowser() }
    const signIn = async () => { throw new Error(reason) }
    await expect(heal({ gh: failing.gh.gh, openBrowser: failing.browser.open, signIn, log: () => {} })).rejects.toThrow(reason)
    expect(failing.browser.closed()).toBe(1)
    const comment = failing.gh.calls.at(-1)!
    expect(comment.slice(0, 3)).toEqual(["issue", "comment", "7"])
    expect(comment[4]).toContain(reason)

    // The same reason with a different link is not news.
    const again = fakeGh([alarm([{ body: comment[4].replace(reason, `${reason} https://www.npmjs.com/auth/cli/0123456789abcdef0123`) }])])
    await expect(heal({ gh: again.gh, openBrowser: fakeBrowser().open, signIn, log: () => {} })).rejects.toThrow(reason)
    expect(again.calls).toHaveLength(1)
  })

  it("repairs with no alarm when forced, and closes an alarm that names no run", async () => {
    const forced = fakeGh([])
    const repair = vi.fn(async () => {})
    await expect(heal({ gh: forced.gh, openBrowser: fakeBrowser().open, signIn: async () => {}, repair, force: true, log: () => {} })).resolves.toBe(0)
    expect(repair).toHaveBeenCalledOnce()
    expect(forced.calls).toHaveLength(1)

    const runless = fakeGh([{ ...alarm(), body: "no link", comments: [] }])
    await expect(heal({ gh: runless.gh, openBrowser: fakeBrowser().open, signIn: async () => {}, repair, log: () => {} })).resolves.toBe(0)
    expect(runless.calls.at(-1)![4]).toContain("No refused run could be re-run (none named)")

    const broken = (args: string[]) => ({ status: 1, stdout: "", output: `gh ${args[0]} down` })
    await expect(heal({ gh: broken, log: () => {} })).rejects.toThrow("gh issue list failed: gh issue down")
  })
})

describe("npm CLI sign-in through the owner's browser", () => {
  function fakeLogin() {
    const child = Object.assign(new EventEmitter(), { stdout: new EventEmitter(), stderr: new EventEmitter(), kill: vi.fn() })
    return { child, start: (args: string[]) => (expect(args).toContain("--auth-type=web"), child) }
  }

  it("approves the link npm prints once, and finishes when npm does", async () => {
    const { child, start } = fakeLogin()
    const approved: string[] = []
    const signedIn = signInNpm({ approve: async (url: string) => { approved.push(url) } }, { start })
    child.stdout.emit("data", "Login at:\nhttps://www.npmjs.com/login?next=/login/cli/a")
    child.stdout.emit("data", "bc\n")
    child.stderr.emit("data", "Press ENTER... https://www.npmjs.com/login?next=/login/cli/abc\n")
    child.emit("close", 0)
    await signedIn
    expect(approved).toEqual(["https://www.npmjs.com/login?next=/login/cli/abc"])
  })

  it("fails with npm's output, or with the browser's reason and stops npm", async () => {
    const npmFails = fakeLogin()
    const failed = signInNpm({ approve: async () => {} }, { start: npmFails.start })
    npmFails.child.stderr.emit("data", "npm error code E500")
    npmFails.child.emit("close", 1)
    await expect(failed).rejects.toThrow("npm login failed:\nnpm error code E500")

    const browserFails = fakeLogin()
    const refused = signInNpm({ approve: async () => { throw new Error("bot check") } }, { start: browserFails.start })
    browserFails.child.stdout.emit("data", "https://www.npmjs.com/login?next=/login/cli/x\n")
    await expect(refused).rejects.toThrow("bot check")
    expect(browserFails.child.kill).toHaveBeenCalled()

    const missing = fakeLogin()
    const unstarted = signInNpm({ approve: async () => {} }, { start: missing.start })
    missing.child.emit("error", new Error("spawn npx ENOENT"))
    await expect(unstarted).rejects.toThrow("could not start npm login: spawn npx ENOENT")

    const silent = fakeLogin()
    await expect(signInNpm({ approve: async () => {} }, { start: silent.start, timeoutMs: 5 })).rejects.toThrow("npm login did not finish")
    expect(silent.child.kill).toHaveBeenCalled()
  })
})

describe("npm trust healer install", () => {
  it("clones main's scripts once and loads a half-hourly launchd job", () => {
    const runs: string[][] = []
    const written: Record<string, string> = {}
    const installed = installHealer({
      home: "/Users/agent",
      run: (args: string[]) => (runs.push(args), { status: 0, output: "" }),
      write: (file: string, text: string) => { written[file] = text },
      exists: () => false,
      pathEnv: "/opt/homebrew/bin:/usr/bin",
      uid: 501,
    })
    expect(installed).toEqual({
      dir: "/Users/agent/.ouro-cli/npm-trust-healer",
      plistPath: "/Users/agent/Library/LaunchAgents/bot.ouro.npm-trust-healer.plist",
      log: "/Users/agent/.ouro-cli/npm-trust-healer.log",
    })
    expect(runs.map((args) => args.slice(0, 2))).toEqual([["git", "clone"], ["git", "-C"], ["launchctl", "bootout"], ["launchctl", "bootstrap"]])
    const plist = written[installed.plistPath]
    expect(plist).toContain("<integer>1800</integer>")
    expect(plist).toContain("pull --quiet --ff-only &amp;&amp; exec node '/Users/agent/.ouro-cli/npm-trust-healer/scripts/npm-trusted-publishers.cjs' heal")
    expect(plist).toContain("<string>/opt/homebrew/bin:/usr/bin</string>")
  })

  it("keeps an existing clone, retries launchd's brief refusal and reports a lasting one", () => {
    let refusals = 1
    const flaky = (args: string[]) => ({ status: args[1] === "bootstrap" && refusals-- > 0 ? 5 : 0, output: "Bootstrap failed: 5" })
    expect(installHealer({ home: "/h", run: flaky, write: () => {}, exists: () => true, pathEnv: "/usr/bin", uid: 1 }).dir).toBe("/h/.ouro-cli/npm-trust-healer")

    const runs: string[][] = []
    const run = (args: string[]) => (runs.push(args), { status: args[1] === "bootstrap" ? 5 : 0, output: "Bootstrap failed: 5" })
    expect(() => installHealer({ home: "/h", run, write: () => {}, exists: () => true, pathEnv: "/usr/bin", uid: 1 }))
      .toThrow("launchctl bootstrap gui/1 /h/Library/LaunchAgents/bot.ouro.npm-trust-healer.plist failed: Bootstrap failed: 5")
    expect(runs.map((args) => args[0])).toEqual(["launchctl", "launchctl", "sleep", "launchctl", "sleep", "launchctl"])
  })

  it("forgets npm's sign-in but keeps the bot-check clearance and other sites' cookies", async () => {
    const deleted: string[] = []
    const send = async (method: string, params: { name?: string }) => {
      if (method === "Storage.getCookies") {
        return { cookies: [
          { name: "_npmjs_session", domain: "www.npmjs.com", path: "/" },
          { name: "cf_clearance", domain: ".npmjs.com", path: "/" },
          { name: "datadome", domain: ".www.npmjs.com", path: "/" },
          { name: "login", domain: ".npmjs.com", path: "/" },
          { name: "session", domain: "webauthn.io", path: "/" },
          { name: "x", domain: "evilnpmjs.com", path: "/" },
        ] }
      }
      deleted.push(params.name!)
      return {}
    }
    await forgetNpmSession(send)
    expect(deleted).toEqual(["_npmjs_session", "login"])
  })
})
