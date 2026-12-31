#!/usr/bin/env node
"use strict"

const assert = require("node:assert/strict")
const fs = require("node:fs")
const http = require("node:http")
const os = require("node:os")
const path = require("node:path")
const { spawn } = require("node:child_process")
const { once } = require("node:events")
const gh = require("../../scripts/github-owner-browser.cjs")
const edge = require("../../scripts/edge-devtools.cjs")

async function main() {
  const [app, out] = process.argv.slice(2)
  assert(app && out, "usage: profile-cleanup-proof.cjs <headless-browser-wrapper> <evidence-directory>")
  assert.equal(process.env.GITHUB_ACTIONS, "true", "real browsers are restricted to disposable GitHub runners")
  fs.mkdirSync(out, { recursive: true })
  const rows = []
  const server = http.createServer((request, response) => {
    if (request.url === "/signin") {
      response.writeHead(302, { "Set-Cookie": "fictional_login=not-a-credential; Max-Age=3600; HttpOnly; SameSite=Lax; Path=/", Location: "/" })
      response.end()
      return
    }
    const signedIn = /fictional_login=/.test(request.headers.cookie || "")
    response.setHeader("Content-Type", "text/html")
    response.end(`<!doctype html><title>Disposable cleanup fixture</title><h1>Disposable cleanup fixture</h1><p>No real account or authentication.</p><p id="state">${signedIn ? "Fictional login present" : "Signed out"}</p>`)
  })
  server.listen(0, "127.0.0.1")
  await once(server, "listening")
  const origin = `http://127.0.0.1:${server.address().port}`
  const navigate = async (tab, route, expected) => {
    const navigation = await tab.page("Page.navigate", { url: origin + route })
    if (navigation.errorText) {
      await screenshot(tab, "navigation-failed")
      throw new Error(`stand-in navigation failed: ${navigation.errorText}`)
    }
    for (let look = 0; look < 40; look++) {
      await edge.sleep(50)
      if (await tab.evaluate('document.querySelector("#state")?.textContent') === expected) return
    }
    await screenshot(tab, "navigation-failed")
    const shown = await tab.evaluate('({ url: location.href, title: document.title, text: document.body?.innerText.slice(0, 500) })')
    throw new Error(`stand-in page did not show ${expected}: ${JSON.stringify(shown)}`)
  }
  const screenshot = async (tab, name) => {
    const { data } = await tab.page("Page.captureScreenshot", { captureBeyondViewport: false })
    fs.writeFileSync(path.join(out, `${name}.png`), Buffer.from(data, "base64"))
  }
  try {
    const controlProfile = fs.mkdtempSync(path.join(os.tmpdir(), "cleanup-proof-control-"))
    let control
    try {
      control = await edge.launchEdge({ profile: controlProfile, app })
      await navigate(await edge.openTab(control), "/signin", "Fictional login present")
      await control.close()
      control = await edge.launchEdge({ profile: controlProfile, app })
      const tab = await edge.openTab(control)
      await navigate(tab, "/", "Fictional login present")
      await screenshot(tab, "control-login-survives-without-cleanup")
    } finally {
      if (control) await control.close()
      await fs.promises.rm(controlProfile, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 })
    }
    for (const entry of ["owner", "shared"]) {
      for (const removal of ["delayed", "permanent-failure", "disposal-failure"]) {
        for (const fails of [false, true]) {
          const label = `${entry}-${removal}-${fails ? "operation-failed" : "success"}`
          let profile
          let attempts = 0
          let writer
          let browser
          const warnings = []
          const launch = async (options) => {
            profile = options.profile
            const beforeClose = removal === "disposal-failure" ? async () => { throw new Error("fictional disconnected cleanup") } : options.beforeClose
            browser = await edge.launchEdge({ ...options, beforeClose, app })
            return browser
          }
          const cleanup = (directory, say) => gh.removeProfile(directory, say, {
            rm: async (target, options) => {
              assert.equal(target, profile)
              if (removal !== "delayed") throw new Error("fictional deletion failure")
              await fs.promises.rm(target, options)
              if (++attempts === 1) {
                const child = spawn(process.execPath, ["-e", 'const fs=require("node:fs");const path=require("node:path");setTimeout(()=>{fs.mkdirSync(process.argv[1],{recursive:true});fs.writeFileSync(path.join(process.argv[1],"fictional-late-writer.txt"),"not a login")},500)', profile], { stdio: "ignore" })
                writer = once(child, "exit").then(([code]) => assert.equal(code, 0))
              }
            },
          })
          const options = {
            owner: async () => ({ username: "fictional", passkey: null }),
            credential: null,
            sharedPasskey: () => async () => ({ username: "fictional", next: async () => {}, settle: async () => {} }),
            launch, cleanup, say: (line) => warnings.push(line),
          }
          try {
            const operation = async (tab) => {
              await navigate(tab, "/signin", "Fictional login present")
              await screenshot(tab, `${label}-before`)
              if (fails) throw new Error("fictional operation failure")
              return "worked"
            }
            const result = entry === "owner" ? gh.withOwnerTab(operation, options) : gh.withSharedTab(operation, options)
            if (fails) await assert.rejects(result, /fictional operation failure/)
            else assert.equal(await result, "worked")
            if (removal === "delayed") {
              if (writer) await writer
              assert(attempts >= 2, "cleanup must notice and remove the late writer's directory")
              await assert.rejects(fs.promises.lstat(profile), { code: "ENOENT" })
              assert.deepEqual(warnings, [])
              rows.push({ entry, removal, outcome: fails ? "failure" : "success", result: "profile absent after late writer", passed: true })
            } else {
              assert.equal(warnings.length, 1)
              assert.match(warnings[0], /may hold a signed-in GitHub session -- delete it by hand/)
              browser = await edge.launchEdge({ profile, app })
              const tab = await edge.openTab(browser)
              await navigate(tab, "/", "Signed out")
              const { cookies } = await browser.send("Storage.getCookies")
              assert(!cookies.some((cookie) => cookie.name === "fictional_login"), "the retained disposable profile must not carry the fictional login")
              await screenshot(tab, `${label}-after`)
              await browser.close()
              browser = null
              rows.push({ entry, removal, outcome: fails ? "failure" : "success", result: "retained profile reopens signed out; warning preserved", passed: true })
            }
          } finally {
            if (browser) await browser.close().catch(() => {})
            if (writer) await writer
            if (profile) await fs.promises.rm(profile, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 })
          }
        }
      }
    }
  } finally {
    server.closeAllConnections()
    await new Promise((resolve) => server.close(resolve))
    fs.writeFileSync(path.join(out, "results.json"), JSON.stringify(rows, null, 2) + "\n")
    const table = "| Entry | Removal | Operation | Observed result |\n|---|---|---|---|\n" + rows.map((row) => `| ${row.entry} | ${row.removal} | ${row.outcome} | ${row.result} |`).join("\n") + "\n"
    process.stdout.write(table)
    if (process.env.GITHUB_STEP_SUMMARY) fs.appendFileSync(process.env.GITHUB_STEP_SUMMARY, table)
  }
  assert.equal(rows.length, 12)
}

main().catch((error) => { process.stderr.write(`${error.stack}\n`); process.exitCode = 1 })
