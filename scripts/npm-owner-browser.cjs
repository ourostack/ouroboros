#!/usr/bin/env node
// The agent's hands on npmjs.com for the npm owner's account, so a trusted-publisher repair needs no one's phone.
// It signs in with the password and software security key in Slugger's vault (item ops/npm/arimendelow) and approves
// npm's CLI sign-in and 2FA links, in Edge driven over the DevTools protocol (edge-devtools.cjs).

const os = require("os")
const path = require("path")
const edge = require("./edge-devtools.cjs")
const { parseVaultJson } = require("./vault-json.cjs")

const VAULT_AGENT = "slugger"
const VAULT_ITEM = "ops/npm/arimendelow"
const CREDENTIAL_ACCESS = path.join(os.homedir(), ".ouro-cli/CurrentVersion/node_modules/@ouro.bot/cli/dist/repertoire/credential-access.js")

/** The owner's npm sign-in from the vault: { username, password, securityKey }. */
async function readOwner({ load = () => require(CREDENTIAL_ACCESS) } = {}) {
  const item = parseVaultJson(await load().getCredentialStore(VAULT_AGENT).getRawSecret(VAULT_ITEM, "password"), `vault:${VAULT_AGENT}:${VAULT_ITEM}`)
  const { password, securityKey } = item.secretFields
  if (!password || !securityKey) throw new Error(`vault:${VAULT_AGENT}:${VAULT_ITEM} needs password and securityKey fields`)
  return { username: item.publicFields.username, password, securityKey: parseVaultJson(securityKey, `vault:${VAULT_AGENT}:${VAULT_ITEM} field securityKey`) }
}

// One profile kept between runs, so npm's bot-check clearance carries over: a fresh profile met the check every time once
// it had started (2026-12-20). npm's own sign-in cookies are deleted at the end of every run (forgetNpmSession).
const PROFILE = path.join(os.homedir(), ".ouro-cli", "npm-trust-healer-profile")
// The cookies that say "this browser passed the bot check"; they carry no access to the account.
const CLEARANCE_COOKIES = new Set(["cf_clearance", "__cf_bm", "_cfuvid", "datadome"])

function launchEdge({ profile = PROFILE } = {}) {
  return edge.launchEdge({ profile, beforeClose: forgetNpmSession })
}

/** Deletes every npmjs.com cookie except the bot-check clearance, so the kept profile never holds a signed-in npm session. */
function forgetNpmSession(send) {
  return edge.forgetSite(send, "npmjs.com", CLEARANCE_COOKIES)
}

const sleep = edge.sleep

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
    const { page, evaluate } = await edge.openTab(browser, { credential: securityKey })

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
