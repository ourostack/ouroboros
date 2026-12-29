#!/usr/bin/env node
// The agent's hands on github.com for the owner's account (arimendelow), so a GitHub web step, such as a package's
// visibility, or a gh sign-in on a new machine, needs no one's phone. It signs in with a passkey in Edge driven over the
// DevTools protocol (edge-devtools.cjs). The owner's real work (package-public, device) uses the passkey the owner
// shares in their own Bitwarden, raising its signature counter by one on each use so the owner's own copy keeps working;
// enrol/check manage the agent's separate enrolled passkey (vault item ops/github/arimendelow).
//
//   enrol                 one time: sign in with the vault's password, wait for the owner's one GitHub Mobile
//                         approval (the digits to pick are printed), add the agent's passkey and keep it in the vault
//   check                 sign in with the agent's enrolled passkey alone, in a fresh profile, and say who it signed in as
//   package-public <org>/<name>
//                         make a container package public (GitHub has no API for this). It can't be made private again.
//   device <code>         approve a gh (OAuth device flow) sign-in code, so `gh auth login` needs no phone
//   copilot-token <token name> <SECRET_NAME> <owner>/<repo>... [--org]
//                         make a token that can only use Copilot and save it as an Actions secret in each repository, or
//                         with --org as one secret of their organization that only they can use. It only ever adds.
//
// Each run signs in in a new profile and deletes it afterwards, so no GitHub session is left on disk.

const { execFile } = require("child_process")
const fs = require("fs")
const os = require("os")
const path = require("path")
const edge = require("./edge-devtools.cjs")
const { parseVaultJson } = require("./vault-json.cjs")

const VAULT_AGENT = "slugger"
const VAULT_ITEM = "ops/github/arimendelow"
const PASSKEY_NAME = "slugger-agent-key"
const CREDENTIAL_ACCESS = path.join(os.homedir(), ".ouro-cli/CurrentVersion/node_modules/@ouro.bot/cli/dist/repertoire/credential-access.js")
const loadVault = () => require(CREDENTIAL_ACCESS).getCredentialStore(VAULT_AGENT)

// Deleting the temp Edge profile matters: it holds a signed-in GitHub session for a real account. A busy Edge can keep
// a handle on a file after close. Retry without blocking writers, and check absence after a quiet interval: rm can
// succeed just before a helper recreates the directory. Never throws: cleanup must not mask the caller's own error.
async function removeProfile(profile, say = (line) => process.stderr.write(`${line}\n`), { rm = fs.promises.rm, stat = fs.promises.lstat, wait = edge.sleep } = {}) {
  let lastError = new Error("the profile still exists")
  let absent = false
  // Chosen for #5036 on 2026-12-29: watch the full 12 seconds for late helpers, rather than ~1.5s. A conservative guess.
  for (let attempt = 0; attempt < 12; attempt++) {
    try { await rm(profile, { recursive: true, force: true }) } catch (error) { lastError = error }
    try { await wait(1000) } catch (error) { lastError = error }
    absent = false
    try { await stat(profile) } catch (error) {
      if (error.code === "ENOENT") absent = true
      else lastError = error
    }
  }
  if (absent) return
  try { say(`could not verify deletion of the sign-in profile at ${profile}; it may hold a signed-in GitHub session -- delete it by hand: ${lastError.message}`) } catch { /* reporting must not mask the caller's error */ }
}

/** The owner's GitHub item from the vault: { username, password, passkey, item }. passkey is null before enrolment. */
async function readOwner({ vault = loadVault } = {}) {
  const item = parseVaultJson(await vault().getRawSecret(VAULT_ITEM, "password"), `vault:${VAULT_AGENT}:${VAULT_ITEM}`)
  const { password, passkey } = item.secretFields
  if (!item.publicFields?.username) throw new Error(`vault:${VAULT_AGENT}:${VAULT_ITEM} needs a public username field`)
  return { username: item.publicFields.username, password, passkey: passkey ? parseVaultJson(passkey, `vault:${VAULT_AGENT}:${VAULT_ITEM} field passkey`) : null, item }
}

/** Adds the passkey to the owner's vault item, keeping every other field. */
async function storePasskey(owner, credential, { vault = loadVault, now = () => new Date() } = {}) {
  const payload = { ...owner.item, schemaVersion: 1, updatedAt: now().toISOString(), secretFields: { ...owner.item.secretFields, passkey: JSON.stringify(credential) } }
  await vault().store(VAULT_ITEM, { password: JSON.stringify(payload) })
}

// The controls click() can press right now, as an expression inside a page script.
const PRESSABLE = `[...document.querySelectorAll("button, a.btn, input[type=submit], summary")].filter((e) => e.offsetParent !== null && !e.disabled)`

// What the page shows, in the terms the steps below act on.
const READ_PAGE = `(() => {
  const text = document.body ? document.body.innerText : ""
  const controls = [...document.querySelectorAll("button, a.btn, input[type=submit]")].filter((e) => e.offsetParent !== null)
  const label = (e) => (e.innerText || e.value || "").trim()
  return {
    url: location.href,
    user: document.querySelector('meta[name="user-login"]')?.content || "",
    passwordForm: !!document.querySelector('input[name="login"]') && !!document.querySelector('input[name="password"]'),
    sudo: /\\/sessions\\/sudo|Confirm access/i.test(location.pathname + " " + text.slice(0, 400)),
    mobileDigits: (text.match(/GitHub Mobile[\\s\\S]{0,200}?\\b(\\d{2,3})\\b/) || [])[1] || "",
    deviceVerification: /\\/sessions\\/verified-device/.test(location.pathname),
    buttons: controls.map(label).filter(Boolean),
    pressable: ${PRESSABLE}.map(label).filter(Boolean),
    // GitHub's own element behind its passkey buttons: on the page or not, and whether the script that makes it work has run.
    webauthn: { onPage: !!document.querySelector("webauthn-get"), defined: !!customElements.get("webauthn-get") },
    inputs: [...document.querySelectorAll("input:not([type=hidden])")].filter((e) => e.offsetParent !== null).map((e) => e.name || e.id || e.type),
    // Only an error a person can see: GitHub keeps hidden error boxes in its pages, and innerText reads those too.
    trouble: [...document.querySelectorAll(".flash-error, .js-flash-alert, [role=alert]")].filter((e) => e.checkVisibility({ checkVisibilityCSS: true })).map((e) => e.innerText.trim()).find(Boolean) || "",
    text: text.slice(0, 2000),
    visible: text.slice(0, 20000),
  }
})()`

const click = (pattern) => `(() => {
  const target = ${PRESSABLE}
    .find((e) => ${pattern}.test((e.innerText || e.value || "").trim()))
  if (target) target.click()
  return !!target
})()`

const fill = (selector, value) => `(() => {
  const input = document.querySelector(${JSON.stringify(selector)})
  if (!input) return false
  input.focus()
  input.value = ${JSON.stringify(value)}
  input.dispatchEvent(new Event("input", { bubbles: true }))
  input.dispatchEvent(new Event("change", { bubbles: true }))
  return true
})()`

/** What a stop keeps of the page, for saveStop(). */
const pageShown = (state, steps, url) => ({ url: state?.url.split("?")[0] ?? url, steps, trouble: state?.trouble ?? "", buttons: state?.buttons ?? [], inputs: state?.inputs ?? [], text: state?.visible ?? "" })

// Both chosen by the agent that fixed #4465, on 2026-12-28, from two page loads on one Mac at a load of about 800; a guess
// with room to spare. One look is at least two seconds.
const LOOKS_FOR_BUTTON = 150 // on top of a flow's own looks: the button came over a minute after the form
const LOOKS_AFTER_PRESS = 20 // at least this many after the first press, so a press on the last look still gets its answer

/**
 * Runs one GitHub flow: open `url`, then on each look at the page, finish when `done(state)` holds, or else take the
 * first of `steps` whose `when(state)` holds. Sign-in with the passkey and GitHub's "confirm access" (sudo) prompt are
 * answered the same way in every flow. Fails with what the page said, or what it offered, if it doesn't get there.
 */
async function drive(tab, { url, done, steps = [], looks = 45, wait = edge.sleep, say = () => {} }) {
  if (url) await tab.page("Page.navigate", { url })
  let last = null
  const acted = new Map()
  let press = null
  // A stop says the steps taken and whether the passkey signed, and carries what the page showed, which main() saves: a
  // real run is too costly to repeat for that.
  const stopped = async (message) => {
    const taken = [...acted.keys()]
    const key = await passkeyAnswer(tab, press, last, steps)
    return Object.assign(new Error(`${message} (steps taken on this page: ${taken.join(", ") || "none"})${key}`), { page: pageShown(last, taken, url) })
  }
  let left = looks
  let leftForButton = LOOKS_FOR_BUTTON
  for (let look = 0; left > 0; look++, left--) {
    await wait(2000)
    last = await tab.evaluate(READ_PAGE)
    if (!last) continue
    if (done(last)) return last
    if (last.trouble && !/passkey/i.test(last.trouble)) throw await stopped(`GitHub said "${last.trouble}" at ${last.url.split("?")[0]}`)
    const step = steps.find((s) => s.when(last))
    if (!step && !press && leftForButton > 0 && steps.some((s) => s.button && s.asked(last))) {
      leftForButton--
      left++
    }
    if (!step) continue
    // Give an action's answer a few looks to land before taking it again.
    if (look - (acted.get(step.name) ?? -Infinity) < 3) continue
    if (step.button) {
      // Once the key has signed, GitHub has its answer or is getting it: another press would only use up another count.
      // The same when its count can't be read.
      if (press?.step === step.name && await signed(tab, press).catch(() => true)) continue
      // A repeat needs the same few looks after it for its answer.
      if (press && left <= 3) continue
      if (!press) left = Math.max(left, LOOKS_AFTER_PRESS + 1)
    }
    acted.set(step.name, look)
    const result = await step.act(tab, last, say, stopped)
    if (step.button && result) press = { ...result, step: step.name, earlier: press?.step === step.name && (press.pressed || press.earlier) }
  }
  throw await stopped(`GitHub did not get there; the page stayed at ${last?.url.split("?")[0] ?? url}, offering: ${last?.buttons.join(" | ") || "nothing"}`)
}

/** Whether the key signed after `press`: its count goes up by one for each signature. */
const signed = async (tab, press) => press.pressed && (await tab.count()) > press.before

/** What became of the passkey, for a stop's message; "" when the page never asked for it. */
async function passkeyAnswer(tab, press, last, steps) {
  if (!press) {
    const waiting = last && steps.find((s) => s.button && s.asked(last))
    if (!waiting) return ""
    return `. The passkey was not pressed${waiting.when(last) ? "" : ": GitHub's button for it was not ready"}`
  }
  if (!press.pressed) return press.earlier ? ". The passkey was pressed and had not signed by the time it was to be pressed again, when its button had gone" : ". The passkey was not pressed: GitHub's button for it had gone by the time the key was ready"
  try {
    if (await signed(tab, press)) return ". The passkey was pressed and signed"
    return `. The passkey was pressed but did not sign${press.earlier ? " on its last press" : ""}`
  } catch (error) { return `. The passkey was pressed, but whether it signed could not be read: ${error.message}` }
}

// GitHub adds its passkey button from a script, on a busy Mac over a minute after the form (2026-12-28, #4465), and a press
// before that does nothing. So a step waits for its button, and arm() runs only then: it saves a shared key's next count
// before the press, a failed save stops before any click, and no count is saved for a press that can't happen. The virtual
// key answers by itself once the button is pressed.
const passkeyStep = (name, asked, button, scriptReady) => ({
  name, asked, button,
  when: (s) => asked(s) && scriptReady(s.webauthn) && s.pressable.some((label) => button.test(label)),
  act: async (tab) => {
    if (await tab.arm() === "signed") return null // the press before this one did it
    const before = await tab.count()
    return { before, pressed: await tab.evaluate(click(button)) }
  },
})
const PASSKEY_STEPS = [
  passkeyStep("passkey sign-in", (s) => s.passwordForm, /^(Sign in with a passkey|Continue with passkey)$/i, (w) => w.defined),
  // Not seen on a real "Confirm access" page: whether it uses the same element. So its script is waited for only when the element is there.
  passkeyStep("confirm access", (s) => s.sudo, /passkey|security key/i, (w) => w.defined || !w.onPage),
]

// The settings page has two forms with a "verify" box, and the other one deletes the package. So every action names the visibility form.
const inVisibilityForm = (body) => `(() => {
  const form = document.querySelector('form[action$="/change_visibility"]')
  const choice = form && form.querySelector('input[type=radio][value="public"]')
  ${body}
})()`

// Selects "public" and returns true, or returns why it can't: GitHub greys the choice out when the organization doesn't allow it.
const CHOOSE_PUBLIC = inVisibilityForm(`if (!choice) return "the dialog has no Public choice"
  if (!choice.disabled) choice.click()
  return choice.checked || "Public can't be selected: " + ((choice.closest("label") || choice.parentElement).innerText || "").replace(/\\s+/g, " ").trim()`)

const typeName = (name) => inVisibilityForm(`const box = form.querySelector('input[name="verify"]')
  box.focus()
  box.value = ${JSON.stringify(name)}
  for (const type of ["input", "change"]) box.dispatchEvent(new Event(type, { bubbles: true }))`)

// Presses the dialog's confirm button, only while "public" is the selected choice.
const PRESS_CONFIRM = inVisibilityForm(`const button = [...form.elements].find((e) => e.type === "submit" && !e.disabled && e.offsetParent !== null && /I understand|change (package )?visibility/i.test(e.innerText || e.value || ""))
  if (!button || !choice.checked) return false
  button.click()
  return true`)

/** A fresh Edge profile with the owner's passkey plugged in; run(tab) does the work; the profile is deleted afterwards. */
async function withOwnerTab(run, { owner = readOwner, launch = edge.launchEdge, credential, cleanup = removeProfile, say = (line) => process.stderr.write(`${line}\n`) } = {}) {
  const who = await owner()
  const key = credential === undefined ? who.passkey : credential
  if (credential === undefined && !key) throw new Error(`vault:${VAULT_AGENT}:${VAULT_ITEM} has no passkey yet; run enrol first`)
  const profile = fs.mkdtempSync(path.join(os.tmpdir(), "github-owner-"))
  let browser
  let browserContextId
  try {
    browser = await launch({ profile, beforeClose: (send) => browserContextId ? send("Target.disposeBrowserContext", { browserContextId }) : Promise.resolve() })
    // Keep login data off disk even if a late writer or a lost DevTools connection prevents cleanup.
    ;({ browserContextId } = await browser.send("Target.createBrowserContext", { disposeOnDetach: true }))
    if (!browserContextId) throw new Error("Edge did not create a disposable browser context")
    return await run(await edge.openTab(browser, { credential: key, transport: "internal", browserContextId }), who)
  } finally {
    try { await browser?.close() } catch { /* deletion still runs if Edge has already gone */ }
    await cleanup(profile, say)
  }
}

const signedInAs = (username) => (s) => s.user.toLowerCase() === username.toLowerCase() && !/\/(login|session)/.test(new URL(s.url).pathname)

/** Signs in with the passkey alone and returns the account it signed in as. */
function check(options = {}) {
  return withOwnerTab(async (tab, who) => {
    await drive(tab, { url: "https://github.com/login", done: signedInAs(who.username), steps: PASSKEY_STEPS, ...options.drive })
    return `signed in to github.com as ${who.username} with the passkey alone`
  }, options)
}

const SHARED_LOGINS = path.join(os.homedir(), ".ouro-cli/CurrentVersion/node_modules/@ouro.bot/cli/dist/repertoire/shared-logins.js")

/** The installed CLI's shared-passkey sign-in, or a clear stop when it is too old to carry the count-safe save. */
function loadSharedPasskey() {
  let mod
  try { mod = require(SHARED_LOGINS) } catch { mod = {} }
  if (typeof mod.sharedPasskeySignIn !== "function") {
    throw new Error("the installed Ouro CLI has no shared-passkey sign-in (update it with `ouro self-update`, then try again)")
  }
  return (rpId) => mod.sharedPasskeySignIn(VAULT_AGENT, rpId)
}

// 25 and 4 seconds: from #4989, where a read of the passkey failed four times in a row and then worked; guess with room to spare
const PASSKEY_READS = 25
const PASSKEY_READ_AGAIN_MS = 4_000

/** The shared passkey. A vault that can't be reached is asked again: nothing has been pressed yet, so that is safe. */
async function readSharedPasskey(read, rpId, wait) {
  for (let left = PASSKEY_READS - 1; ; left--) {
    try { return await read(rpId) } catch (error) {
      if (left <= 0 || !/^vault request to /.test(error.message)) throw error
    }
    await wait(PASSKEY_READ_AGAIN_MS)
  }
}

/**
 * Runs `run(tab, who)` signed in with the passkey the owner shares in Bitwarden, in a fresh Edge profile that is
 * deleted afterwards. Resolves the passkey (feature-detecting the installed CLI and refusing a bad counter) and checks
 * it carries a username before any browser opens, so a stop leaves nothing on screen. Before closing — even when `run`
 * fails — it raises the vault counter to whatever the key reached, so the vault is never left behind GitHub.
 */
async function withSharedTab(run, { sharedPasskey = loadSharedPasskey, rpId = "github.com", launch = edge.launchEdge, cleanup = removeProfile, say = (line) => process.stderr.write(`${line}\n`), drive: { wait = edge.sleep } = {} } = {}) {
  const signin = await readSharedPasskey(sharedPasskey(), rpId, wait)
  if (!signin.username) throw new Error(`the shared login for ${rpId} has no username; add one to the shared item`)
  const profile = fs.mkdtempSync(path.join(os.tmpdir(), "github-shared-"))
  let browser
  let browserContextId
  let tab
  let outcome
  try {
    browser = await launch({ profile, beforeClose: (send) => browserContextId ? send("Target.disposeBrowserContext", { browserContextId }) : Promise.resolve() })
    ;({ browserContextId } = await browser.send("Target.createBrowserContext", { disposeOnDetach: true }))
    if (!browserContextId) throw new Error("Edge did not create a disposable browser context")
    tab = await edge.openTab(browser, { credential: signin.credential, transport: "internal", shared: { next: signin.next }, browserContextId })
    outcome = { ok: true, value: await run(tab, signin) }
  } catch (error) {
    outcome = { ok: false, error }
  }
  // Settle the count the key actually reached back to the vault before closing, whether or not the run worked. This
  // matters most when a stray assertion pushed the key past the vault -- exactly when the owner's own copy would be
  // refused if the vault lagged -- so a settle failure is reported with the count reached, never hidden. The run's
  // own error still wins; a failure to settle after a working run is itself a failure worth throwing.
  let settleError
  let reached
  if (tab) {
    try {
      reached = await tab.count()
      if (reached !== undefined) await signin.settle(reached)
    } catch (error) {
      settleError = error
      try { say(`could not settle the shared ${rpId} passkey counter to ${reached}: ${error.message}`) } catch { /* reporting must not skip cleanup */ }
    }
  }
  // Clean up with each step guarded, so a close or remove failure can neither skip the profile delete (leaving a
  // GitHub session on disk) nor replace the run's own error or the settle error we mean to throw.
  try { await browser?.close() } catch { /* deletion still runs if Edge has already gone */ }
  await cleanup(profile, say)
  if (!outcome.ok) throw outcome.error
  if (settleError) throw settleError
  return outcome.value
}

/** Makes a container package public through its settings page; confirms it by pulling a token anonymously. */
function packagePublic(spec, { fetch = globalThis.fetch, ...options } = {}) {
  const [org, name] = spec.split("/")
  if (!org || !name) throw new Error(`package-public takes <org>/<name>, got "${spec}"`)
  const anonymousPull = async () => (await fetch(`https://ghcr.io/token?scope=repository:${org}/${name}:pull`)).ok
  // The already-public check runs before any sign-in, so a package that is already public needs no browser at all.
  return (async () => {
  if (await anonymousPull()) return `ghcr.io/${org}/${name} is already public`
  return withSharedTab(async (tab, who) => {
    await drive(tab, { url: "https://github.com/login", done: signedInAs(who.username), steps: PASSKEY_STEPS, ...options.drive })
    let confirmed = false
    let before
    let after
    try {
      after = await drive(tab, {
        url: `https://github.com/orgs/${org}/packages/container/${name}/settings`,
        // Done once confirm was pressed and its dialog has gone. That alone proves nothing; the anonymous pull below does.
        done: (s) => confirmed && !s.sudo && !s.inputs.includes("verify"),
        steps: [
          ...PASSKEY_STEPS,
          { name: "confirm", when: (s) => s.inputs.includes("verify"), act: async (t, s, _say, stopped) => {
            before = pageShown(s, ["open dialog"])
            const chosen = await t.evaluate(CHOOSE_PUBLIC)
            if (chosen !== true) throw await stopped(`Confirm was not pressed, so nothing changed. ${chosen}`)
            await t.evaluate(typeName(name))
            confirmed = await t.evaluate(PRESS_CONFIRM)
          } },
          { name: "open dialog", when: (s) => s.buttons.some((b) => /^Change visibility$/i.test(b)), act: (t) => t.evaluate(click("/^Change visibility$/i")) },
        ],
        ...options.drive,
      })
    } catch (error) {
      if (error.page) error.page.before = before
      throw error
    }
    for (let i = 0; i < 10; i++) {
      if (await anonymousPull()) return `ghcr.io/${org}/${name} is public: an anonymous pull token now comes back`
      await (options.drive?.wait ?? edge.sleep)(3000)
    }
    // GitHub's notices use the same markup for good and bad news, so what it said is reported only when the pull fails.
    const said = after.trouble ? ` GitHub said "${after.trouble}".` : ""
    throw Object.assign(new Error(`Confirm was pressed with Public selected, but ghcr.io/${org}/${name} still refuses an anonymous pull.${said}`), { page: { ...pageShown(after, ["confirm"]), before } })
  }, options)
  })()
}

// Each box is named by its place in the dashed code: user-code-0 to -3, the dash at -4, then -5 to -8. So fill by name, not by order.
const typeDeviceCode = (chars) => `(() => {
  const boxes = [...document.querySelectorAll('input[name^="user-code"], input[id^="user-code"]')]
  const place = (b) => Number(((b.name || b.id).match(/\\d+$/) || [])[0])
  const dashed = ${JSON.stringify(`${chars.slice(0, 4)}-${chars.slice(4)}`)}
  const text = boxes.some((b) => place(b) === 8) ? dashed : ${JSON.stringify(chars)}
  for (const b of boxes) {
    b.value = boxes.length === 1 ? dashed : text[place(b)] || ""
    b.dispatchEvent(new Event("input", { bubbles: true }))
  }
  return boxes.length
})()`

const FIND_AUTHORIZE = `(() => {
  const button = [...document.querySelectorAll("button, input[type=submit]")].find((e) => e.offsetParent !== null && /^Authorize github$/i.test((e.innerText || e.value || "").trim()))
  if (!button) return null
  button.scrollIntoView({ block: "center" })
  const box = button.getBoundingClientRect()
  return { x: box.x + box.width / 2, y: box.y + box.height / 2 }
})()`

// GitHub keeps this button disabled until the page has focus and gets real pointer input, so a scripted click() does nothing.
async function pressAuthorize(tab) {
  await tab.page("Emulation.setFocusEmulationEnabled", { enabled: true })
  const at = await tab.evaluate(FIND_AUTHORIZE)
  if (!at) return
  await tab.page("Input.dispatchMouseEvent", { type: "mouseMoved", ...at, button: "none", clickCount: 0 })
  for (const type of ["mousePressed", "mouseReleased"]) await tab.page("Input.dispatchMouseEvent", { type, ...at, button: "left", clickCount: 1 })
}

/** Approves a gh device-flow code (the XXXX-XXXX that `gh auth login` prints). */
function approveDevice(code, options = {}) {
  if (!/^[A-Z0-9]{4}-?[A-Z0-9]{4}$/i.test(code)) throw new Error(`device takes the 8-character code gh prints, got "${code}"`)
  const typeCode = typeDeviceCode(code.replace("-", "").toUpperCase())
  return withSharedTab(async (tab, who) => {
    const signedInText = new RegExp(`Signed in as\\s+${who.username}(?![\\w-])`)
    await drive(tab, { url: "https://github.com/login", done: signedInAs(who.username), steps: PASSKEY_STEPS, ...options.drive })
    await drive(tab, {
      url: "https://github.com/login/device",
      done: (s) => /all set|device (is now )?connected|you may now close/i.test(s.text),
      steps: [
        ...PASSKEY_STEPS,
        // GitHub first asks which signed-in account approves the code; a fresh profile holds only the owner's.
        { name: "account", when: (s) => /\/login\/device\/select_account/.test(s.url) && signedInText.test(s.text), act: (t) => t.evaluate(click("/^Continue$/i")) },
        // Only gh's own button, which names the app's owner. A bare "Authorize" beside an organization starts its single sign-on, which isn't ours to do.
        { name: "authorize", when: (s) => s.buttons.some((b) => /^Authorize github$/i.test(b)), act: pressAuthorize },
        { name: "past single sign-on", when: (s) => /\/login\/device\/confirmation/.test(s.url) && s.buttons.some((b) => /^Continue$/i.test(b)), act: (t) => t.evaluate(click("/^Continue$/i")) },
        { name: "code", when: (s) => s.inputs.some((n) => /user-code/i.test(n)), act: async (t) => {
          await t.evaluate(typeCode)
          await t.evaluate(click("/^Continue$/i"))
        } },
      ],
      ...options.drive,
    })
    return `approved gh device code ${code} as ${who.username}`
  }, options)
}

const TOKENS = "https://github.com/settings/personal-access-tokens"
const COPILOT_TOKEN_USAGE = "copilot-token <token name> <SECRET_NAME> <owner>/<repo>... [--org]"
// 365: Copilot 2026-12-29, what the tokens made by hand for the same job were given, and GitHub allows 366; nobody asked for less
const TOKEN_DAYS = 365
// 90 looks a second apart: Copilot 2026-12-29, a token took over 8 seconds to show on a busy Mac; guess with room to spare
const PAGE_LOOKS = 90

// 20 looks 3 seconds apart: Copilot 2026-12-29, for a secret GitHub took and doesn't list yet; guess, not measured
const SAVED_LOOKS = 20

/** Runs gh, handing it `input`: { ok, out, error }. Never rejects. */
const runGh = (args, input = "") => new Promise((resolve) => {
  const child = execFile("gh", args, { timeout: 120_000 }, (error, out, err) => resolve({ ok: !error, out, error: (err.trim() || error?.message || "").replace(/\s+/g, " ") }))
  child.stdin.on("error", () => {}) // gh stopped before it read it; its own error says why
  child.stdin.end(input)
})

const TOKEN_LIST = `(() => document.readyState === "complete" && {
  names: [...document.querySelectorAll("h3 a")].filter((a) => /\\/personal-access-tokens\\/\\d+$/.test(a.getAttribute("href"))).map((a) => a.innerText.trim()),
  more: !!document.querySelector("a[rel=next]"),
})()`

// true, or why the token form isn't the one the address asked for.
const tokenFormIsRight = (name, username) => `(() => {
  const at = (selector) => document.querySelector(selector)
  if (at("#user_programmatic_access_name")?.value !== ${JSON.stringify(name)}) return "its name box doesn't hold the name"
  if ((at("#resource-owner-select-panel-button")?.innerText || "").trim() !== ${JSON.stringify(username)}) return "its resource owner isn't ${username}"
  if (!at("#install_target_none")?.checked) return "it doesn't stop at public repositories"
  return true
})()`

// The page and its dialog each have a "Generate token". Only the dialog's makes the token, and it says what the token can do.
// The page's own only opens the dialog, and does nothing until its script has loaded, so it is pressed until the dialog is open.
const TOKEN_DIALOG = `(() => {
  const dialog = document.querySelector("dialog#fgpat-confirmation-dialog")
  if (dialog && dialog.open) return dialog.innerText.replace(/\\s+/g, " ").trim()
  document.querySelector("button.js-integrations-install-form-submit")?.click()
  return ""
})()`
const MAKE_TOKEN = `(() => {
  const button = [...document.querySelectorAll("dialog#fgpat-confirmation-dialog button[type=submit]")].find((e) => !e.disabled && e.innerText.trim() === "Generate token")
  if (button) button.click()
  return !!button
})()`
const NEW_TOKEN = `document.querySelector("input#new-access-token")?.value || ""`

const orgSecretsPath = (org) => `/organizations/${org}/settings/secrets/actions`
const ORG_SECRET_LIST = `document.readyState === "complete" && [...document.querySelectorAll('code[data-testid$="-name"]')].map((e) => e.innerText.trim())`
// GitHub's page names each repository's box by the repository's number.
const inOrgSecretForm = (ids, body) => `(() => {
  const form = document.querySelector("form.js-encrypt-submit")
  if (!form) return ""
  const ids = ${JSON.stringify(ids)}
  const boxes = [...form.querySelectorAll('input[name="repository_ids[]"]')]
  const wanted = boxes.filter((b) => ids.some((id) => b.id.endsWith("--" + id)))
  const selected = form.querySelector('input[name="visibility"][value="VISIBILITY_SELECTED_REPOSITORIES"]');
  ${body}
})()`

/** Asks the page for `expression` until it gives something, and returns that, or its last answer. A page that is changing can fail to answer. */
async function until(tab, expression, { wait = edge.sleep, enough = Boolean } = {}) {
  let answer
  for (let look = 0; look < PAGE_LOOKS; look++) {
    answer = await tab.evaluate(expression).catch(() => answer)
    if (enough(answer)) return answer
    await wait(1000)
  }
  return answer
}

/** Opens a page of the signed-in account's settings, once `ready(state)` holds, answering "confirm access" on the way. */
function openSettings(tab, url, ready, how) {
  const here = new URL(url)
  return drive(tab, { url, steps: PASSKEY_STEPS, ...how, done: (s) => new URL(s.url).pathname === here.pathname && !s.sudo && !s.passwordForm && ready(s) })
}

async function tokenNames(tab, how) {
  const names = []
  for (let page = 1; ; page++) {
    await openSettings(tab, `${TOKENS}?page=${page}`, (s) => /Fine-grained personal access tokens/.test(s.visible) && s.url.endsWith(`page=${page}`), how)
    const list = await until(tab, TOKEN_LIST, how)
    if (!list) throw new Error("GitHub's list of tokens did not finish loading")
    names.push(...list.names)
    if (!list.more) return names
  }
}

/** Fills in and sends the organization's form for a new secret. Nothing is sent unless exactly `ids` are chosen. */
async function addOrgSecret(tab, org, secret, token, ids, how) {
  await openOrgSecretForm(tab, org, ids, how)
  await tab.evaluate(fill("form.js-encrypt-submit #name", secret))
  await tab.evaluate(fill("form.js-encrypt-submit #secret_value", token))
  await tab.evaluate(inOrgSecretForm(ids, "(selected.closest('label') || selected).click()"))
  const step = async (body, or) => { if (!await until(tab, inOrgSecretForm(ids, body), how)) throw new Error(or) }
  await step("return selected.checked && !form.querySelector('.js-repository-items-dialog').hidden", 'the page did not take "Selected repositories"')
  await tab.evaluate(inOrgSecretForm(ids, `form.querySelector("#selected-repos-summary").click()
    for (const box of wanted) if (!box.checked) box.click()`))
  await step(`const button = [...form.querySelectorAll("button.js-btn-select-repositories")].find((e) => !e.disabled)
    if (button) button.click()
    return !!button`, 'the page did not offer "Update selection"')
  await step(`const button = [...form.querySelectorAll("button[type=submit]")].find((e) => !e.disabled && e.innerText.trim() === "Add secret")
    if (!button || !selected.checked || boxes.filter((b) => b.checked).length !== ids.length || !wanted.every((b) => b.checked)) return false
    button.click()
    return true`, '"Add secret" was not pressed: the page did not show exactly the chosen repositories')
  if (!await until(tab, `location.pathname === ${JSON.stringify(orgSecretsPath(org))}`, how)) {
    const said = (await tab.evaluate(READ_PAGE))?.trouble
    throw new Error(`"Add secret" was pressed, and GitHub ${said ? `said "${said}"` : "did not answer"}`)
  }
}

async function openOrgSecretForm(tab, org, ids, how) {
  await openSettings(tab, `https://github.com${orgSecretsPath(org)}/new`, (s) => s.inputs.includes("name"), how)
  const found = await until(tab, inOrgSecretForm(ids, `return document.readyState === "complete" && { offered: ids.filter((id) => wanted.some((b) => b.id.endsWith("--" + id))) }`), how)
  const missing = ids.length - (found?.offered.length ?? 0)
  if (missing) throw new Error(`${org}'s page for a new secret doesn't offer ${missing} of the chosen repositories`)
}

const and = (list) => list.join(", ").replace(/, ([^,]*)$/, " and $1")

/**
 * Makes a fine-grained token that can only use Copilot, saves it as an Actions secret and reads the secret back by name in
 * each repository. All it can check is checked before the token is made; it stops if the token's name or the secret is
 * already there, and never changes or deletes one. The token goes from GitHub's page to the secret through memory alone.
 */
async function copilotToken(args, { gh = runGh, fetch = globalThis.fetch, launch = edge.launchHeadless, ...options } = {}) {
  const org = args.includes("--org")
  const [name = "", asked = "", ...repos] = args.filter((arg) => arg !== "--org")
  const secret = asked.toUpperCase() // as GitHub keeps it
  if (!/^[^\s-]\S*( \S+)*$/.test(name) || !/^(?!GITHUB_)[A-Z_][A-Z0-9_]*$/.test(secret) || !repos.length || !repos.every((repo) => /^[\w.-]+\/[\w.-]+$/.test(repo))) {
    throw new Error(`usage: github-owner-browser.cjs ${COPILOT_TOKEN_USAGE}\n  for example: copilot-token my-app-ci COPILOT_GITHUB_TOKEN my-org/my-app\n  a secret's name has letters, digits and _, and doesn't start with a digit or GITHUB_`)
  }
  const how = options.drive ?? {}
  const wait = how.wait ?? edge.sleep
  const names = async (repo, kind) => {
    const listed = await gh(["api", "--paginate", `repos/${repo}/actions/${kind}`, "--jq", ".secrets[].name"])
    if (!listed.ok) throw new Error(`the Actions secrets of ${repo} can't be listed: ${listed.error}`)
    return listed.out.split("\n").filter(Boolean)
  }

  const saved = async (repo) => ((await names(repo, "secrets")).includes(secret) ? "secret" : (await names(repo, "organization-secrets")).includes(secret) ? "organization secret" : "")
  const refuseSaved = async () => {
    for (const repo of all) {
      const kind = await saved(repo)
      if (kind) throw new Error(`${repo} already has the ${kind} ${secret}, and this never replaces one. Give this one another secret name; to renew that one, delete it first`)
    }
  }

  const nothing = (error) => { error.message = `Nothing was made: ${error.message}`; throw error }
  let owner
  let targets
  let all
  try {
    targets = await Promise.all(repos.map(async (repo) => {
      const read = await gh(["api", `repos/${repo}`, "--jq", "{id, full_name, admin: .permissions.admin, owner: .owner.login, type: .owner.type}"])
      if (!read.ok) throw new Error(`${repo} can't be read: ${read.error}`)
      const found = JSON.parse(read.out)
      if (!found.admin) throw new Error(`gh's account isn't an admin of ${repo}, so it can't add a secret there`)
      return found
    }))
    targets = targets.filter((target, i) => targets.findIndex((other) => other.id === target.id) === i)
    owner = targets[0].owner
    if (org && !targets.every((t) => t.type === "Organization" && t.owner === owner)) throw new Error("--org makes one secret for repositories of one organization, and these aren't")
    all = targets.map((target) => target.full_name)
    await refuseSaved()
  } catch (error) { nothing(error) }

  const ids = targets.map((target) => target.id)
  let token = ""
  let pressed = false
  let result = ""
  const hide = (value) => (token ? JSON.parse(JSON.stringify(value).replaceAll(token, "<token>")) : value)
  try {
    return await withSharedTab(async (tab, who) => {
      try {
        await drive(tab, { url: "https://github.com/login", done: signedInAs(who.username), steps: PASSKEY_STEPS, ...how })
        if ((await tokenNames(tab, how)).includes(name)) throw new Error(`${who.username} already has a token called "${name}". Give this one another name`)
        if (org) {
          await openSettings(tab, `https://github.com${orgSecretsPath(owner)}`, (s) => /Organization secrets/.test(s.visible), how)
          const listed = await until(tab, ORG_SECRET_LIST, how)
          if (!listed) throw new Error(`${owner}'s list of secrets did not finish loading`)
          if (listed.includes(secret)) throw new Error(`${owner} already has an organization secret ${secret}, for other repositories, and this never changes one. Give this one another name`)
          await openOrgSecretForm(tab, owner, ids, how)
        }
        const form = new URLSearchParams({ name, description: `Copilot only. For the Actions secret ${secret} of ${and(all)}.`, target_name: who.username, expires_in: String(TOKEN_DAYS), user_copilot_requests: "read" })
        await openSettings(tab, `${TOKENS}/new?${form}`, (s) => s.inputs.includes("user_programmatic_access[name]"), how)
        const right = await until(tab, tokenFormIsRight(name, who.username), { wait, enough: (answer) => answer === true })
        if (right !== true) throw new Error(`GitHub's form for a new token isn't as asked: ${right}`)
        const onlyCopilot = (text) => !!text?.endsWith(` ${name} grants you 1 account permission: Copilot Requests Read-only Cancel Generate token`)
        const dialog = await until(tab, TOKEN_DIALOG, { wait, enough: onlyCopilot })
        if (!onlyCopilot(dialog)) throw new Error(`GitHub's dialog doesn't say the token can only use Copilot. It says: ${dialog || "nothing"}`)
        await refuseSaved() // again: signing in can take minutes, and another agent may have saved one meanwhile
        pressed = true
        if (!await tab.evaluate(MAKE_TOKEN)) {
          pressed = false
          throw new Error('the dialog has no "Generate token" to press')
        }
        token = await until(tab, NEW_TOKEN, how)
        if (!token) throw new Error("GitHub showed no token")

        let answer
        for (let tries = 0; tries < 5 && !answer?.ok; tries++) {
          if (tries) await wait(3000)
          answer = await fetch("https://api.githubcopilot.com/models", { headers: { Authorization: `Bearer ${token}` } }).catch((error) => ({ status: error.message }))
        }
        if (!answer.ok) throw new Error(`Copilot didn't take the token (${answer.status})`)

        const why = []
        const taken = []
        if (org) await addOrgSecret(tab, owner, secret, token, ids, how).catch((error) => why.push(error.message))
        else for (const repo of all) {
          // GitHub has no "only if it is new", so this looks once more right before it saves.
          const there = await saved(repo).catch((error) => error.message)
          if (there) {
            taken.push(repo)
            why.push(/secret$/.test(there) ? `someone else saved the ${there} ${secret} in ${repo} meanwhile, and it was left alone` : there)
            continue
          }
          const set = await gh(["secret", "set", secret, "--repo", repo], token)
          if (!set.ok) why.push(`${repo}: ${set.error}`)
        }
        // What each repository lists decides, not what the save answered: one that said it failed may have landed.
        let missing = all.filter((repo) => !taken.includes(repo))
        const looks = why.length ? 5 : SAVED_LOOKS
        const unread = new Set()
        for (let tries = 0; tries < looks && missing.length; tries++) {
          if (tries) await wait(3000)
          const left = []
          for (const repo of missing) {
            unread.delete(repo)
            const listed = await names(repo, org ? "organization-secrets" : "secrets").catch((error) => { unread.add(repo); why.push(error.message); return [] })
            if (!listed.includes(secret)) left.push(repo)
          }
          missing = left
        }
        missing = [...taken, ...missing]
        const ends = /It will expire on (.+?)\. /.exec(dialog)?.[1]
        const made = `Made the token "${name}", which can only use Copilot${ends ? ` and ends on ${ends}` : ""}.`
        if (missing.length) {
          const has = all.filter((repo) => !missing.includes(repo))
          const absent = missing.filter((repo) => !unread.has(repo))
          throw Object.assign(new Error([made,
            absent.length && `It is NOT saved as ${secret} in ${and(absent)}.`,
            unread.size && `Whether it is saved as ${secret} in ${and([...unread])} could not be read.`,
            has.length && `It is saved in ${and(has)}.`,
            why.length && `Why: ${[...new Set(why)].join("; ")}.`,
            org && (has.length || unread.size || !why.length)
              ? `The organization secret may be there all the same: look at its repositories at https://github.com${orgSecretsPath(owner)} before anything else.`
              : "The token can't be read again. For what is missing, run this again with another token name" + (has.length || unread.size ? "." : `, and delete "${name}" at ${TOKENS}.`),
          ].filter(Boolean).join(" ")), { told: true })
        }
        result = `${made} It is saved as ${org ? `${owner}'s organization secret` : "the secret"} ${secret}, and ${and(all)} ${all.length > 1 ? "list" : "lists"} it.`
        return result
      } catch (error) {
        if (!error.page) error.page = pageShown(await tab.evaluate(READ_PAGE).catch(() => null), [], TOKENS)
        throw error
      }
    }, { ...options, launch })
  } catch (error) {
    if (result) error.message = `${result} After that: ${error.message}`
    else if (token && !error.told) error.message = `The token "${name}" was made, but it was not saved as a secret: ${error.message}. Run this again with another token name, and delete "${name}" at ${TOKENS}`
    else if (pressed && !token) error.message = `"Generate token" was pressed for "${name}" and nothing was saved: ${error.message}. The token may exist: look at ${TOKENS}, delete it there if it does, and run this again`
    else if (!pressed) error.message = `Nothing was made: ${error.message}`
    error.message = hide(error.message)
    if (error.page) error.page = hide(error.page)
    throw error
  }
}

/**
 * One time: signs in with the vault's password, waits up to ten minutes for the owner's GitHub Mobile approval
 * (printing the digits to pick), adds the passkey, names it, and keeps it in the vault item.
 */
function enrol({ store = storePasskey, ...options } = {}) {
  return withOwnerTab(async (tab, who) => {
    if (!who.password) throw new Error(`vault:${VAULT_AGENT}:${VAULT_ITEM} needs a password field to enrol`)
    let told = ""
    await drive(tab, {
      url: "https://github.com/login",
      done: signedInAs(who.username),
      looks: 300,
      steps: [
        { name: "password", when: (s) => s.passwordForm, act: async (t) => {
          await t.evaluate(fill('input[name="login"]', who.username))
          await t.evaluate(fill('input[name="password"]', who.password))
          await t.evaluate(`document.querySelector('input[name="password"]').form.requestSubmit()`)
        } },
        { name: "mobile", when: (s) => s.mobileDigits && s.mobileDigits !== told, act: (t, s, say) => {
          told = s.mobileDigits
          say(`On GitHub Mobile, approve the sign-in by picking ${s.mobileDigits}.`)
        } },
        { name: "two-factor", when: (s) => /\/sessions\/two-factor/.test(s.url) && !s.mobileDigits && !told, act: (t, s, say) => {
          told = "page"
          say(`GitHub asks for a second factor: ${s.text.split("\n").filter(Boolean).slice(0, 6).join(" / ")}`)
        } },
        { name: "device verification", when: (s) => s.deviceVerification, act: () => {
          throw new Error("GitHub asked for an emailed device verification code; read it from the owner's inbox and enter it, then run enrol again")
        } },
      ],
      ...options.drive,
    })
    say(options, "Signed in. Adding the passkey.")
    await drive(tab, {
      url: "https://github.com/settings/security",
      done: (s) => new RegExp(PASSKEY_NAME).test(s.text),
      steps: [
        { name: "confirm access", when: (s) => s.sudo, act: () => { throw new Error("GitHub asked to confirm access right after sign-in; run enrol again") } },
        { name: "nickname", when: (s) => s.inputs.some((n) => /nickname|name/i.test(n)), act: async (t) => {
          await t.evaluate(`(() => { const i = [...document.querySelectorAll("input:not([type=hidden])")].find((e) => /nickname|name/i.test(e.name || e.id)); i.value = ${JSON.stringify(PASSKEY_NAME)}; i.dispatchEvent(new Event("input", { bubbles: true })) })()`)
          await t.evaluate(click("/^(Save|Done|Add passkey)$/i"))
        } },
        { name: "add", when: (s) => s.buttons.some((b) => /^Add (a )?passkey$/i.test(b)), act: (t) => t.evaluate(click("/^Add (a )?passkey$/i")) },
      ],
      ...options.drive,
    })
    const made = (await tab.credentials()).find((c) => c.rpId === "github.com")
    if (!made) throw new Error("GitHub lists the passkey, but the browser's key holds no github.com credential")
    await store(who, made)
    return `passkey ${PASSKEY_NAME} added to github.com/${who.username} and kept at vault:${VAULT_AGENT}:${VAULT_ITEM}`
  }, { ...options, credential: null })
}

function say(options, line) {
  (options.drive?.say ?? sayLine)(line)
}

function sayLine(line) {
  process.stdout.write(`${line}\n`)
}

/** Saves what the page showed when a flow stopped, for this account only, with anything long enough to be a token blanked. */
function saveStop(page, dir = os.tmpdir()) {
  const file = path.join(fs.mkdtempSync(path.join(dir, "github-stop-")), "page.json")
  fs.writeFileSync(file, `${JSON.stringify(page, null, 2).replace(/[A-Za-z0-9_-]{30,}/g, "<blanked>")}\n`, { mode: 0o600 })
  return file
}

async function main(argv) {
  const [command, arg, ...more] = argv
  const options = { drive: { say: sayLine } }
  const run = {
    enrol: () => enrol(options),
    check: () => check(options),
    "package-public": () => packagePublic(arg ?? "", options),
    device: () => approveDevice(arg ?? "", options),
    "copilot-token": () => copilotToken([arg ?? "", ...more], options),
  }[command]
  if (!run) throw new Error(`usage: github-owner-browser.cjs enrol | check | package-public <org>/<name> | device <code> | ${COPILOT_TOKEN_USAGE}`)
  sayLine(await run())
}

if (require.main === module) {
  main(process.argv.slice(2)).catch((error) => {
    process.stderr.write(`${error.message}\n`)
    if (error.page) process.stderr.write(`what the page showed is saved in ${saveStop(error.page)}\n`)
    process.exit(1)
  })
}

module.exports = { approveDevice, check, copilotToken, drive, enrol, main, packagePublic, readOwner, removeProfile, saveStop, storePasskey, typeDeviceCode, withOwnerTab, withSharedTab, FIND_AUTHORIZE, PASSKEY_NAME, READ_PAGE, VAULT_ITEM }
