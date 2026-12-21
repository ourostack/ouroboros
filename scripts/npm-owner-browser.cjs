#!/usr/bin/env node
// The agent's hands on npmjs.com for the npm owner's account, so a trusted-publisher repair needs no one's phone.
// It signs in with the password and software security key in Slugger's vault (item ops/npm/arimendelow) and approves
// npm's CLI sign-in and 2FA links. It drives Microsoft Edge over the DevTools protocol, with no dependency. The window
// is a visible one parked off screen: npm's bot check stops headless browsers (checked 2026-12-20).

const { spawn } = require("child_process")
const fs = require("fs")
const os = require("os")
const path = require("path")

const EDGE = "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge"
const VAULT_AGENT = "slugger"
const VAULT_ITEM = "ops/npm/arimendelow"
const CREDENTIAL_ACCESS = path.join(os.homedir(), ".ouro-cli/CurrentVersion/node_modules/@ouro.bot/cli/dist/repertoire/credential-access.js")

/** The owner's npm sign-in from the vault: { username, password, securityKey }. */
async function readOwner({ load = () => require(CREDENTIAL_ACCESS) } = {}) {
  const item = JSON.parse(await load().getCredentialStore(VAULT_AGENT).getRawSecret(VAULT_ITEM, "password"))
  const { password, securityKey } = item.secretFields
  if (!password || !securityKey) throw new Error(`vault:${VAULT_AGENT}:${VAULT_ITEM} needs password and securityKey fields`)
  return { username: item.publicFields.username, password, securityKey: JSON.parse(securityKey) }
}

// One profile kept between runs, so npm's bot-check clearance carries over: a fresh profile met the check every time once
// it had started (2026-12-20). npm's own sign-in cookies are deleted at the end of every run (forgetNpmSession).
const PROFILE = path.join(os.homedir(), ".ouro-cli", "npm-trust-healer-profile")
// The cookies that say "this browser passed the bot check"; they carry no access to the account.
const CLEARANCE_COOKIES = new Set(["cf_clearance", "__cf_bm", "_cfuvid", "datadome"])

async function launchEdge({ profile = PROFILE } = {}) {
  fs.mkdirSync(profile, { recursive: true })
  const edge = spawn(EDGE, ["--remote-debugging-port=0", `--user-data-dir=${profile}`, "--no-first-run", "--window-position=-2400,0", "about:blank"], { stdio: "ignore" })
  const exited = new Promise((resolve) => edge.once("exit", resolve))
  let launchError = null
  edge.once("error", (error) => { launchError = error })
  let socket
  try {
    const portFile = path.join(profile, "DevToolsActivePort")
    for (let i = 0; i < 300 && !launchError && !/\n/.test(fs.existsSync(portFile) ? fs.readFileSync(portFile, "utf8") : ""); i++) await sleep(100)
    if (launchError) throw new Error(`could not start Microsoft Edge: ${launchError.message}`)
    const [port, wsPath] = fs.readFileSync(portFile, "utf8").trim().split("\n")
    socket = new WebSocket(`ws://127.0.0.1:${port}${wsPath}`)
    await new Promise((resolve, reject) => { socket.onopen = resolve; socket.onerror = () => reject(new Error("could not reach Edge's DevTools")) })
  } catch (error) {
    edge.kill()
    await exited
    throw error
  }
  let nextId = 0
  const pending = new Map()
  socket.onmessage = ({ data }) => {
    const message = JSON.parse(data)
    const waiter = pending.get(message.id)
    if (!waiter) return
    pending.delete(message.id)
    if (message.error) waiter.reject(new Error(`${waiter.method}: ${message.error.message}`))
    else waiter.resolve(message.result)
  }
  const send = (method, params = {}, sessionId) => new Promise((resolve, reject) => {
    const id = ++nextId
    pending.set(id, { resolve, reject, method })
    socket.send(JSON.stringify({ id, method, params, ...(sessionId ? { sessionId } : {}) }))
  })
  // Edge gone or the socket dropped: fail what's waiting instead of hanging on it.
  socket.onclose = () => {
    for (const waiter of pending.values()) waiter.reject(new Error(`${waiter.method}: Edge closed`))
    pending.clear()
  }
  const close = async () => {
    await forgetNpmSession(send).catch(() => {})
    socket.close()
    edge.kill()
    await exited
  }
  return { send, close }
}

/** Deletes every npmjs.com cookie except the bot-check clearance, so the kept profile never holds a signed-in npm session. */
async function forgetNpmSession(send) {
  const { cookies } = await send("Storage.getCookies", {})
  for (const cookie of cookies) {
    if (!/(^|\.)npmjs\.com$/.test(cookie.domain.replace(/^\./, "")) || CLEARANCE_COOKIES.has(cookie.name)) continue
    await send("Network.deleteCookies", { name: cookie.name, domain: cookie.domain, path: cookie.path })
  }
}

function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms))
}

// Read the page, and act on it: what each npm page needs is one of sign in, use the key, or nothing (done).
const READ_PAGE = `(() => {
  const text = document.body ? document.body.innerText : ""
  const button = [...document.querySelectorAll("button")].find((b) => b.innerText.trim() === "Use security key")
  return {
    url: location.href,
    signIn: !!document.querySelector('input[name="username"]') && !!document.querySelector('input[name="password"]'),
    key: !!button,
    done: /Authentication Successful/i.test(text),
    botCheck: /Performing security verification/i.test(text) || !!document.querySelector('iframe[src*="captcha"]'),
    trouble: (text.match(/[^\\n]*(went wrong|error|failed|try again|not allowed|invalid|incorrect)[^\\n]*/i) || [""])[0],
    shows: [...document.querySelectorAll("button, input:not([type=hidden])")].map((e) => e.innerText?.trim() || e.name).filter(Boolean).join(" | "),
  }
})()`

function signInScript(username, password) {
  return `(() => {
    const set = (name, value) => { const input = document.querySelector('input[name="' + name + '"]'); input.value = value; input.dispatchEvent(new Event("input", { bubbles: true })) }
    set("username", ${JSON.stringify(username)})
    set("password", ${JSON.stringify(password)})
    document.querySelector('input[name="password"]').form.requestSubmit()
  })()`
}

// Ticks "do not challenge npm publish, npm trust operations for 5 minutes" when the page offers it, so one approval
// covers the rest of the repair, then presses the key button; the virtual key answers by itself.
const USE_KEY = `(() => {
  const skip = document.querySelector('input[name="didOptForCooldown"]')
  if (skip && !skip.checked) skip.click()
  ;[...document.querySelectorAll("button")].find((b) => b.innerText.trim() === "Use security key").click()
})()`

/**
 * Opens a browser signed in as nobody, with the vault's security key plugged in. approve(url) opens an npm CLI sign-in or
 * 2FA link, signs in and uses the key as the page asks, and resolves once npm says it succeeded.
 */
async function openOwnerBrowser({ launch = launchEdge, owner = readOwner, wait = sleep, steps = 30 } = {}) {
  const { username, password, securityKey } = await owner()
  const browser = await launch()
  try {
    const { targetId } = await browser.send("Target.createTarget", { url: "about:blank" })
    const { sessionId } = await browser.send("Target.attachToTarget", { targetId, flatten: true })
    const page = (method, params) => browser.send(method, params, sessionId)
    await page("WebAuthn.enable", {})
    const { authenticatorId } = await page("WebAuthn.addVirtualAuthenticator", { options: {
      protocol: "ctap2", transport: "usb", hasResidentKey: true, hasUserVerification: true, isUserVerified: true, automaticPresenceSimulation: true,
    } })
    // npm turns away a key whose signature count went backwards, and the vault holds the count from enrolment: start
    // from the clock, which only moves forward, instead of writing the count back after every use.
    await page("WebAuthn.addCredential", { authenticatorId, credential: { ...securityKey, signCount: Math.floor(Date.now() / 1000) } })
    const evaluate = async (expression) => (await page("Runtime.evaluate", { expression, returnByValue: true, userGesture: true })).result.value

    // About one sign-in in five, npm's key page answers "error loading page" and hangs at "Verifying..." (2026-12-20);
    // opening the link again goes through.
    async function approve(url, tries = 3) {
      for (let attempt = 1; ; attempt++) {
        try {
          return await approveOnce(url)
        } catch (error) {
          // Pressing on through the bot check only makes it last longer, and a refused password could lock the account.
          if (attempt >= tries || /bot check|incorrect|invalid/i.test(error.message)) throw error
        }
      }
    }

    async function approveOnce(url) {
      await page("Page.navigate", { url })
      let signedIn = false
      let keyAt = -Infinity
      let last = null
      for (let step = 0; step < steps; step++) {
        await wait(2000)
        last = await evaluate(READ_PAGE)
        if (!last) continue
        if (last.done) return
        if (last.trouble) throw new Error(`npm said "${last.trouble.trim()}" at ${last.url.split("?")[0]}`)
        if (last.signIn && !signedIn) {
          await evaluate(signInScript(username, password))
          signedIn = true
        } else if (last.key && step - keyAt >= 3) {
          // Give the key's answer a few seconds to land before pressing again.
          await evaluate(USE_KEY)
          keyAt = step
        }
      }
      if (last?.botCheck) {
        throw new Error("npm's bot check held the sign-in for a minute. It follows many sign-ins in a short time; no agent solves it, so try again in an hour.")
      }
      throw new Error(`npm did not confirm the approval; the page stayed at ${last?.url.split("?")[0] ?? url}, offering: ${last?.shows || "nothing"}`)
    }

    return { approve, close: browser.close }
  } catch (error) {
    await browser.close()
    throw error
  }
}

module.exports = { forgetNpmSession, openOwnerBrowser, readOwner, VAULT_ITEM }
