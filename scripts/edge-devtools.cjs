// Microsoft Edge driven over the DevTools protocol, with no dependency, for the owner browsers (npm-owner-browser.cjs,
// github-owner-browser.cjs). The window is a visible one parked off screen: npm's bot check stops headless browsers
// (checked 2026-12-20).

const { spawn } = require("child_process")
const fs = require("fs")

const EDGE = "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge"

/** Starts Edge on `profile`. close() runs beforeClose(send) first (to forget a site's sign-in), then quits Edge. */
async function launchEdge({ profile, beforeClose = async () => {}, app = EDGE }) {
  const portFile = `${profile}/DevToolsActivePort`
  fs.rmSync(portFile, { force: true }) // Edge leaves it behind when it quits, and the last run's port is dead (#2912).
  const edge = spawn(app, ["--remote-debugging-port=0", `--user-data-dir=${profile}`, "--no-first-run", "--window-position=-2400,0", "about:blank"], { stdio: "ignore" })
  const exited = new Promise((resolve) => edge.once("close", resolve))
  let launchError = null
  edge.once("error", (error) => { launchError = error })
  let socket
  try {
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
    await beforeClose(send).catch(() => {})
    socket.close()
    edge.kill()
    await exited
  }
  return { send, close }
}

/**
 * Opens a tab with a virtual authenticator plugged in that answers by itself. With `credential`, it holds that key;
 * its signature count starts from the clock, which only moves forward, because sites turn away a key whose count went
 * backwards and the vault keeps the count from enrolment. Returns the tab's page(method, params), evaluate(expression)
 * and credentials(), which reads back the keys the authenticator holds (a passkey made during enrolment).
 */
async function openTab(browser, { credential, transport = "usb" } = {}) {
  const { targetId } = await browser.send("Target.createTarget", { url: "about:blank" })
  const { sessionId } = await browser.send("Target.attachToTarget", { targetId, flatten: true })
  const page = (method, params) => browser.send(method, params, sessionId)
  await page("WebAuthn.enable", {})
  const { authenticatorId } = await page("WebAuthn.addVirtualAuthenticator", { options: {
    protocol: "ctap2", transport, hasResidentKey: true, hasUserVerification: true, isUserVerified: true, automaticPresenceSimulation: true,
  } })
  if (credential) await page("WebAuthn.addCredential", { authenticatorId, credential: { ...credential, signCount: Math.floor(Date.now() / 1000) } })
  const evaluate = async (expression) => (await page("Runtime.evaluate", { expression, returnByValue: true, userGesture: true })).result.value
  const credentials = async () => (await page("WebAuthn.getCredentials", { authenticatorId })).credentials
  return { page, evaluate, credentials }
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

module.exports = { forgetSite, launchEdge, openTab, sleep }
