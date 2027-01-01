// Microsoft Edge driven over the DevTools protocol, with no dependency, for the owner browsers (npm-owner-browser.cjs,
// github-owner-browser.cjs). The window is a visible one parked off screen: npm's bot check stops headless browsers
// (checked 2026-12-20). GitHub takes a headless one, and Chrome as well as Edge (checked 2026-12-29).

const { spawn } = require("child_process")
const fs = require("fs")

const EDGE = "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge"
const CHROME = "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"

// 180: Copilot 2026-12-29, Chrome took over 30 seconds to start on a Mac at a load of about 250; guess with room to spare
const HEADLESS_STARTS_WITHIN_S = 180

/** launchEdge with no window, in Edge or else in Chrome. */
function launchHeadless(options) {
  return launchEdge({ ...options, app: fs.existsSync(EDGE) ? EDGE : CHROME, args: ["--headless=new", "--disable-extensions"], startsWithin: HEADLESS_STARTS_WITHIN_S })
}

// macOS runs a page nobody can see at its lowest priority unless these are given. On a full Mac (31 December 2026, load 380)
// GitHub's sign-in page then hadn't loaded after 14 minutes; with them it was signed in after 6 seconds.
const KEEP_PACE = ["--disable-renderer-backgrounding", "--disable-backgrounding-occluded-windows", "--disable-background-timer-throttling"]

/** Starts Edge on `profile`. close() runs beforeClose(send) first (to forget a site's sign-in), then quits Edge. */
async function launchEdge({ profile, beforeClose = async () => {}, app = EDGE, args = [], startsWithin = 30 }) {
  const called = app === CHROME ? "Google Chrome" : "Microsoft Edge"
  const portFile = `${profile}/DevToolsActivePort`
  fs.rmSync(portFile, { force: true }) // Edge leaves it behind when it quits, and the last run's port is dead (#2912).
  const edge = spawn(app, ["--remote-debugging-port=0", `--user-data-dir=${profile}`, "--no-first-run", ...KEEP_PACE, "--window-position=-2400,0", ...args, "about:blank"], { stdio: "ignore" })
  const exited = new Promise((resolve) => edge.once("close", resolve))
  let launchError = null
  edge.once("error", (error) => { launchError = error })
  let socket
  try {
    for (let i = 0; i < startsWithin * 10 && !launchError && !/\n/.test(fs.existsSync(portFile) ? fs.readFileSync(portFile, "utf8") : ""); i++) await sleep(100)
    if (launchError) throw new Error(`could not start ${called}: ${launchError.message}`)
    if (!fs.existsSync(portFile)) throw new Error(`${called} had not started after ${startsWithin} seconds`)
    const [port, wsPath] = fs.readFileSync(portFile, "utf8").trim().split("\n")
    socket = new WebSocket(`ws://127.0.0.1:${port}${wsPath}`)
    await new Promise((resolve, reject) => { socket.onopen = resolve; socket.onerror = () => reject(new Error(`could not reach ${called}'s DevTools`)) })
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
    if (socket.readyState !== WebSocket.OPEN) return reject(new Error(`${method}: Edge closed`))
    const id = ++nextId
    pending.set(id, { resolve, reject, method })
    try { socket.send(JSON.stringify({ id, method, params, ...(sessionId ? { sessionId } : {}) })) } catch (error) {
      pending.delete(id)
      reject(error)
    }
  })
  // Edge gone or the socket dropped: fail what's waiting instead of hanging on it.
  socket.onclose = () => {
    for (const waiter of pending.values()) waiter.reject(new Error(`${waiter.method}: Edge closed`))
    pending.clear()
  }
  let closing
  const close = () => closing ??= (async () => {
    let timer
    try {
      // Chosen for #5036 on 2026-12-29: local cleanup commands get 5s before shutdown proceeds. A conservative guess.
      await Promise.race([
        beforeClose(send),
        new Promise((_, reject) => { timer = setTimeout(() => reject(new Error("Edge cleanup timed out")), 5000) }),
      ])
    } catch { /* a lost DevTools connection must not prevent shutdown and profile removal */ }
    finally { clearTimeout(timer) }
    socket.close()
    edge.kill()
    await exited
  })()
  return { send, close }
}

/**
 * Opens a tab with a virtual authenticator plugged in that answers by itself. With `credential`, it holds that key.
 *
 * An agent-only key (no `shared`) starts its signature count from the clock, which only moves forward, because sites
 * turn away a key whose count went backwards and the vault keeps the count from enrolment; the authenticator then adds
 * one for each assertion, so repeated presses stay in order on their own.
 *
 * A `shared` key is one the owner also uses, so its count has to stay in step in the vault its copies read. Before each
 * press, call arm(): for a shared key it reads the stored count fresh, saves count + 1, and only then sets the key to
 * send that same number (shared.next() does the read-save-readback and returns it; it throws, and arm() with it, if the
 * save did not land, so a lost save never signs). The authenticator adds one to a credential's count for each assertion,
 * so to send exactly `n` the stored count is set to n - 1; a plain re-add of a key that already exists fails, so the
 * reset removes it first. When an earlier press signs while the count is being saved, arm() leaves the key alone and
 * returns "signed": don't press again. Returns the tab's page(method, params), evaluate(expression), credentials() and arm().
 */
async function openTab(browser, { credential, transport = "usb", shared, browserContextId } = {}) {
  const { targetId } = await browser.send("Target.createTarget", { url: "about:blank", ...(browserContextId ? { browserContextId } : {}) })
  const { sessionId } = await browser.send("Target.attachToTarget", { targetId, flatten: true })
  const page = (method, params) => browser.send(method, params, sessionId)
  await page("WebAuthn.enable", {})
  const { authenticatorId } = await page("WebAuthn.addVirtualAuthenticator", { options: {
    protocol: "ctap2", transport, hasResidentKey: true, hasUserVerification: true, isUserVerified: true, automaticPresenceSimulation: true,
  } })
  // An agent-only key is added once with the clock and left to auto-increment. A shared key is left out until arm()
  // adds it with the saved number, so a press that somehow fired before its count was saved finds no key and fails
  // rather than signing with a made-up count below the vault's — the very regression this path exists to avoid.
  if (credential && !shared) await page("WebAuthn.addCredential", { authenticatorId, credential: { ...credential, signCount: Math.floor(Date.now() / 1000) } })
  const evaluate = async (expression) => (await page("Runtime.evaluate", { expression, returnByValue: true, userGesture: true })).result.value
  const credentials = async () => (await page("WebAuthn.getCredentials", { authenticatorId })).credentials
  // What the virtual key's counter reads right now (it holds just our one credential); undefined before it is added.
  // After an assertion this is the number the key last sent, so the caller can keep the vault from falling behind it.
  const count = async () => { const held = await credentials(); return held.length ? held[0].signCount : undefined }
  const arm = async () => {
    if (!credential || !shared) return
    // Pass the count the key has already reached so a stray assertion since the last press is caught up, then save the
    // next number and read it back before letting the press fire; a save that did not land throws and stops the press.
    const reached = (await count()) ?? 0
    const send = await shared.next(reached)
    // The save takes a while, and an earlier press can sign during it. Resetting the key would lose sight of that.
    if (((await count()) ?? 0) > reached) return "signed"
    await page("WebAuthn.removeCredential", { authenticatorId, credentialId: credential.credentialId }).catch(() => {})
    await page("WebAuthn.addCredential", { authenticatorId, credential: { ...credential, signCount: send - 1 } })
  }
  return { page, evaluate, credentials, count, arm }
}

/** Deletes every cookie of `site` (a domain such as npmjs.com) except those named in `keep`. */
async function forgetSite(send, site, keep = new Set()) {
  const { cookies } = await send("Storage.getCookies", {})
  const pattern = new RegExp(`(^|\\.)${site.replace(/\./g, "\\.")}$`)
  for (const cookie of cookies) {
    if (!pattern.test(cookie.domain.replace(/^\./, "")) || keep.has(cookie.name)) continue
    await send("Network.deleteCookies", { name: cookie.name, domain: cookie.domain, path: cookie.path })
  }
}

function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms))
}

module.exports = { forgetSite, launchEdge, launchHeadless, openTab, sleep }
